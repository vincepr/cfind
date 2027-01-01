//! Finds the best symbols for a query without looking at most of them in detail.
//!
//! 1. Every distinct name is scored once per term. Besides its own score, a name records how many
//!    of the term's last characters it contains in order, its `suffix`.
//! 2. All symbols are scanned. Scopes track how many of the term's first characters they contain in
//!    order, their `progress`. A qualified name can contain the whole term only if progress and
//!    suffix add up to its length, which rejects nearly every symbol after one addition.
//! 3. Most remaining scores follow from what is known about scope and name. The others get an upper
//!    bound first and are computed from text only if that bound could still make the result list.
//!
//! All shortcuts are exact: results equal those of scoring every qualified name from its text,
//! which `exhaustive` does.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::Result;
use rayon::prelude::*;

use super::{
    Collapse,
    files::{FileKeys, MAX_FILE_KEY},
    kind_rank,
    score::{
        Alphabet, BOUNDARY, Canonical, EXACT, OTHER, PREFIX, SEPARATOR, SUBSEQUENCE_MINIMUM_LENGTH,
        SUBSTRING, Scratch, TYPO_LIMIT, TYPO_MINIMUM_LENGTH, closeness, contained_similarity,
        similarity, subsequence_bound,
    },
};
use crate::index::{
    CorruptIndex, FileBlobs, Index, Names,
    format::{BlobVisitor, Decoded, NAMES_PER_CHUNK, Section, Skip, StringChunk, SymbolColumns},
};

/// Only this many leading characters of a term take part in the progress and suffix test.
const MAX_FILTER_LENGTH: usize = 63;
/// Longer queries are scored exhaustively, which bounds the memory for per-name tables.
const MAX_TABLE_TERMS: usize = 16;
/// Flag for "has a score of its own" in `NameTable::reach`. Larger than any filter length.
const SCORED: u8 = 1 << 7;
/// Undecided matches a worker collects before it has to score them.
const MAX_UNDECIDED: usize = 1 << 17;

const COVERED_SHIFT: u32 = 51;
/// Queries with more terms than this do not rank by further ones.
const MAX_RANKED_TERMS: usize = (1 << 12) - 1;

/// Position in the ranking; larger is better. The upper half is the `rank` built from scores and
/// file, the lower half orders equal ranks by file and position in it.
pub(super) type Key = u128;

fn full_key(rank: u64, file: u32, symbol: u32) -> Key {
    u128::from(rank) << 64 | u128::from(!(u64::from(file) << 32 | u64::from(symbol)))
}

/// File and position in the file.
pub(super) fn location(key: Key) -> (u32, u32) {
    let location = !(key as u64);
    ((location >> 32) as u32, location as u32)
}

/// One row of the result list.
pub(super) struct Hit {
    pub key: Key,
    /// For `Collapse::Type`: how many symbols the row stands for, and the best match among them if
    /// the row is named after another one.
    pub matches: Option<usize>,
    pub best: Option<Key>,
}

struct Term {
    codes: Vec<u8>,
    /// Characters taking part in the filter.
    filter: usize,
    /// Positions of every code in the first 64 characters.
    positions: Box<[u64; 256]>,
    /// Bit per code, see `code_bit`. Shared bits only weaken the tests using them.
    present: u64,
    /// The last character in the filter, and that with the one before. 0 if bits are shared.
    last: u64,
    last_two: u64,
    /// The term's `Lane`, and its first bit there.
    lane: usize,
    shift: u32,
}

/// Matches several terms against a name at once. A term with `n` characters in the filter owns
/// `n + 1` bits, of which one is set: bit `k` stands for "between characters k and k + 1". Every
/// character of the name moves the bits that it matches by one.
struct Lane {
    /// Bit `k + 1` of a term is set if its character `k` has the code.
    codes: Box<[u64; 256]>,
    /// The same by ASCII byte.
    bytes: Box<[u64; 256]>,
    /// All terms at their end.
    end: u64,
    /// The last characters of all terms, see `code_bit`.
    last: u64,
}

impl Lane {
    /// Assigns every term to a lane.
    fn assign(terms: &mut [Term], alphabet: &Alphabet) -> Vec<Self> {
        let mut lanes: Vec<Self> = Vec::new();
        let mut used = u64::BITS;
        for term in terms {
            let bits = term.filter as u32 + 1;
            if used + bits > u64::BITS {
                used = 0;
                lanes.push(Self {
                    codes: Box::new([0; 256]),
                    bytes: Box::new([0; 256]),
                    end: 0,
                    last: 0,
                });
            }
            (term.lane, term.shift) = (lanes.len() - 1, used);
            let lane = &mut lanes[term.lane];
            for (position, code) in term.codes[..term.filter].iter().enumerate() {
                lane.codes[usize::from(*code)] |= 2 << (used as usize + position);
            }
            lane.end |= 1 << (used + bits - 1);
            lane.last |= code_bit(term.codes[term.filter - 1]);
            used += bits;
        }
        for lane in &mut lanes {
            for byte in 0..128 {
                lane.bytes[usize::from(byte)] = lane.codes[usize::from(alphabet.ascii(byte))];
            }
        }
        lanes
    }

    /// Matches the ends of the terms against the end of a name, given by its moves from the back.
    #[inline]
    fn backward(&self, moves: impl Iterator<Item = u64>) -> u64 {
        moves.fold(self.end, |state, possible| {
            let hit = state & possible;
            state & !hit | hit >> 1
        })
    }

    /// Continues matching the beginnings of the terms.
    #[inline]
    fn forward(&self, state: u64, codes: &[u8]) -> u64 {
        codes.iter().fold(state, |state, code| {
            let hit = state << 1 & self.codes[usize::from(*code)];
            state & !(hit >> 1) | hit
        })
    }
}

impl Term {
    /// The term's position in the state of its lane.
    #[inline]
    fn position(&self, state: u64) -> usize {
        let own = state >> self.shift & u64::MAX >> (63 - self.filter);
        own.trailing_zeros() as usize
    }
}

/// Summary of a name for one term: score, and whether the term could straddle the name's start or
/// end.
#[derive(Clone, Copy, Default)]
struct NameInfo(u16);

/// Lengths are stored in a byte; longer names have to be looked at.
const LONG_NAME: usize = 255;
const INFO_BYTES: usize = 2;

impl NameInfo {
    fn new(score: u32, head: bool, tail: bool) -> Self {
        Self(score as u16 | u16::from(head) << 14 | u16::from(tail) << 15)
    }
    fn from_row(row: &[u8]) -> Self {
        Self(u16::from_le_bytes([row[0], row[1]]))
    }
    fn score(self) -> u32 {
        u32::from(self.0 & 0x3fff)
    }
    fn head(self) -> bool {
        self.0 >> 14 & 1 == 1
    }
    fn tail(self) -> bool {
        self.0 >> 15 == 1
    }
}

/// Everything known about names.
struct NameTable {
    /// For every name and term the suffix length, plus `SCORED` if the name itself matches. This is
    /// all that is read for most symbols.
    reach: Vec<u8>,
    /// For every name and term.
    info: Vec<NameInfo>,
    /// Canonical lengths, at most `LONG_NAME`.
    lengths: Vec<u8>,
    /// By chunk, the names that enclose others.
    scopes: Vec<ScopeNames>,
}

/// What entering a scope needs, next to each other in memory: for every name its length, its info
/// for each term, and its codes.
#[derive(Default)]
struct ScopeNames {
    ends: Vec<u32>,
    rows: Vec<u8>,
}

impl NameTable {
    fn scope(&self, name: u32) -> Option<&[u8]> {
        let chunk = self.scopes.get(name as usize / NAMES_PER_CHUNK)?;
        let position = name as usize % NAMES_PER_CHUNK;
        let end = *chunk.ends.get(position)?;
        let start = match position {
            0 => 0,
            _ => chunk.ends[position - 1],
        };
        let row = chunk.rows.get(start as usize..end as usize)?;
        // Names that enclose nothing have no row.
        (!row.is_empty()).then_some(row)
    }
}

pub(super) struct Engine<'a> {
    index: &'a Index,
    pub names: Names,
    pub blobs: FileBlobs,
    files: FileKeys<'a>,
    alphabet: Alphabet,
    terms: Vec<Term>,
    lanes: Vec<Lane>,
    /// Canonical lengths of qualified names that can be typo matches.
    typo_lengths: Range<usize>,
    table: Option<NameTable>,
    namespace_kind: Option<u8>,
    /// Kinds in index order: whether searched, and their part of the rank.
    kinds: Vec<(bool, u64)>,
    collapse: Collapse,
    limit: usize,
    /// Rank below which nothing can make the result list any more.
    threshold: AtomicU64,
}

pub(super) struct Query<'a> {
    pub terms: &'a [String],
    pub kind: Option<&'a str>,
    pub collapse: Collapse,
    pub limit: usize,
}

impl<'a> Engine<'a> {
    pub(super) fn new(
        index: &'a Index,
        query: &Query<'_>,
        files: impl FnOnce() -> Decoded<FileKeys<'a>> + Send,
        exhaustive: bool,
    ) -> Result<Self> {
        let (alphabet, codes) = Alphabet::new(query.terms)?;
        let mut terms = codes
            .into_iter()
            .map(|codes| {
                let mut positions = Box::new([0; 256]);
                for (position, code) in codes.iter().take(64).enumerate() {
                    positions[usize::from(*code)] |= 1 << position;
                }
                let filter = codes.len().min(MAX_FILTER_LENGTH);
                let last = |count: usize| {
                    let codes = &codes[filter.saturating_sub(count)..filter];
                    match codes.iter().any(|code| *code >= MAX_CODE_BIT) {
                        true => 0,
                        false => codes.iter().fold(0, |bits, code| bits | code_bit(*code)),
                    }
                };
                Term {
                    filter,
                    last: last(1),
                    last_two: last(2),
                    present: codes.iter().fold(0, |bits, code| bits | code_bit(*code)),
                    codes,
                    positions,
                    lane: 0,
                    shift: 0,
                }
            })
            .collect::<Vec<_>>();
        let lanes = Lane::assign(&mut terms, &alphabet);
        let exhaustive = exhaustive || terms.len() > MAX_TABLE_TERMS;
        let (names, (files, blobs)) = rayon::join(
            || -> Decoded<(Names, Option<NameTable>)> {
                if exhaustive {
                    return Ok((index.names()?, None));
                }
                let (names, table) = NameTable::build(index, &alphabet, &terms, &lanes)?;
                Ok((names, Some(table)))
            },
            || rayon::join(files, || index.file_blobs()),
        );
        let (names, table) = names?;
        Ok(Self {
            index,
            names,
            blobs: blobs?,
            files: files?,
            alphabet,
            typo_lengths: {
                let lengths = terms.iter().map(|term| term.codes.len());
                let lengths = lengths.filter(|length| *length >= TYPO_MINIMUM_LENGTH);
                let start = lengths.clone().min().unwrap_or(TYPO_LIMIT) - TYPO_LIMIT;
                start..lengths.max().map_or(0, |length| length + TYPO_LIMIT + 1)
            },
            terms,
            lanes,
            table,
            namespace_kind: index.header.namespace_kind(),
            kinds: index
                .header
                .kinds
                .iter()
                .map(|kind| {
                    let wanted = query.kind.is_none_or(|filter| kind == filter);
                    (wanted, u64::from(2 - kind_rank(kind)))
                })
                .collect(),
            collapse: query.collapse,
            limit: query.limit,
            threshold: AtomicU64::new(0),
        })
    }

    /// The result list, best first.
    pub(super) fn run(&mut self) -> Decoded<Vec<Hit>> {
        let workers = self.scan(|| Worker::new(self, Goal::Best))?;
        let mut best = Best::default();
        let mut undecided = Vec::new();
        let mut chains = Vec::new();
        for worker in workers {
            best.merge(worker.best);
            let offset = chains.len() as u32;
            chains.extend(worker.chains);
            undecided.extend(worker.undecided.into_iter().map(|mut candidate| {
                candidate.chain.0 += offset;
                candidate
            }));
        }
        best.shrink(self);
        self.decide(undecided, &chains, &mut best)?;
        best.shrink(self);
        let mut hits = best
            .entries
            .iter()
            .map(|(key, _)| Hit {
                key: *key,
                matches: None,
                best: None,
            })
            .collect::<Vec<_>>();
        if self.collapse == Collapse::Type {
            self.count_groups(&best.entries, &mut hits)?;
        }
        Ok(hits)
    }

    /// Completes the rows of `Collapse::Type`: counts every match of the listed groups, and finds
    /// the declaration of the type itself, which names the row if it matched, too.
    fn count_groups(&mut self, entries: &[(Key, u64)], hits: &mut [Hit]) -> Decoded<()> {
        let groups = entries
            .iter()
            .enumerate()
            .map(|(row, (_, group))| (*group, row))
            .collect::<HashMap<_, _>>();
        let repositories = entries
            .iter()
            .map(|(key, _)| self.index.repository_of(location(*key).0))
            .collect::<HashSet<_>>();
        self.files
            .retain_repositories(|repository| repositories.contains(&repository));
        let workers = self.scan(|| Worker::new(self, Goal::Count(&groups)))?;
        for hit in hits.iter_mut() {
            hit.matches = Some(0);
        }
        for worker in workers {
            for (row, count) in worker.counts {
                if let Some(matches) = &mut hits[row].matches {
                    *matches += count;
                }
            }
            for (row, key) in worker.declarations {
                let hit = &mut hits[row];
                match hit.best {
                    // Another worker found a declaration, too.
                    Some(_) => hit.key = hit.key.max(key),
                    None => hit.best = Some(std::mem::replace(&mut hit.key, key)),
                }
            }
        }
        Ok(())
    }

    /// Walks all symbol chunks in parallel.
    fn scan<'w>(&'w self, worker: impl Fn() -> Worker<'w> + Sync) -> Decoded<Vec<Worker<'w>>>
    where
        'a: 'w,
    {
        let header = &self.index.header;
        (0..header.first_blobs.len())
            .into_par_iter()
            .try_fold(&worker, |mut worker, chunk| {
                let raw = self.index.read_chunk(Section::Symbols, chunk)?;
                let mut columns = SymbolColumns::new(&raw, header)?;
                let blobs = self.index.blobs_in_chunk(chunk);
                let mut others = self.blobs.other_files(blobs.start);
                for blob in blobs {
                    let head = self.blobs.head(blob)?;
                    worker.files.clear();
                    if let Some(file) = self.blobs.first_file(blob) {
                        worker.add_file(file);
                    }
                    while let Some(((other, file), rest)) = others.split_first()
                        && *other as usize == blob
                    {
                        worker.add_file(*file);
                        others = rest;
                    }
                    if worker.files.is_empty() {
                        columns.walk(head.symbols(), &mut Skip)?;
                        continue;
                    }
                    worker.levels.clear();
                    worker.states.clear();
                    worker.update_needs();
                    worker.symbol = 0;
                    if let Goal::Best = worker.goal {
                        let covered = self.threshold.load(Ordering::Relaxed) >> COVERED_SHIFT;
                        worker.needed_terms = (covered as usize & MAX_RANKED_TERMS).max(1);
                    }
                    worker.separator = if head.rust_separator() { "::" } else { "." };
                    columns.walk(head.symbols(), &mut worker)?;
                }
                Ok(worker)
            })
            .collect()
    }

    /// Scores undecided matches, most promising first, until the rest cannot matter.
    fn decide(
        &self,
        mut undecided: Vec<Undecided>,
        chains: &[u32],
        best: &mut Best,
    ) -> Decoded<()> {
        let threshold = self.threshold.load(Ordering::Relaxed);
        undecided.retain(|candidate| candidate.bound >= threshold);
        undecided.par_sort_unstable_by_key(|candidate| Reverse(candidate.bound));
        // Small batches first: they raise the threshold for the rest.
        let mut size = 512;
        let mut rest = undecided.as_slice();
        while let Some(first) = rest.first() {
            if first.bound < self.threshold.load(Ordering::Relaxed) {
                break;
            }
            let batch;
            (batch, rest) = rest.split_at(size.min(rest.len()));
            size = (size * 2).min(1 << 16);
            let found = batch
                .par_chunks(256)
                .map(|candidates| {
                    let mut text = TextScorer::default();
                    let mut best = Best::default();
                    for candidate in candidates {
                        if candidate.bound < self.threshold.load(Ordering::Relaxed) {
                            continue;
                        }
                        let (start, length) = candidate.chain;
                        let chain = chains
                            .get(start as usize..)
                            .and_then(|chain| chain.get(..length as usize))
                            .unwrap_or_default();
                        let scores = text.score(self, candidate.name, chain)?;
                        let file_key = self.files.key(candidate.file)?;
                        let rank = self.rank(scores, candidate.kind, file_key);
                        let key = full_key(rank, candidate.file, candidate.symbol);
                        best.offer(self, key, || candidate.group);
                    }
                    Ok(best)
                })
                .collect::<Decoded<Vec<_>>>()?;
            for found in found {
                best.merge(found);
            }
            best.shrink(self);
        }
        Ok(())
    }

    /// Packs the ranking criteria into one number, most important first: whether all terms match,
    /// how many do, how many equal the short name, the mean score, the kind, and the file.
    fn rank(&self, scores: Scores, kind: u8, file_key: u32) -> u64 {
        let terms = self.terms.len() as u32;
        let clamp = |count: u32| u64::from(count).min(MAX_RANKED_TERMS as u64);
        u64::from(scores.covered == terms) << 63
            | clamp(scores.covered) << COVERED_SHIFT
            | clamp(scores.exact) << 39
            | (scores.total / u64::from(terms)) << 25
            | self.kinds[usize::from(kind)].1 << 23
            | u64::from(file_key)
    }
}

impl NameTable {
    fn build(
        index: &Index,
        alphabet: &Alphabet,
        terms: &[Term],
        lanes: &[Lane],
    ) -> Decoded<(Names, Self)> {
        let header = &index.header;
        let count = terms.len();
        let mut reach = vec![0; header.names * count];
        let mut info = vec![NameInfo::default(); header.names * count];
        let mut lengths = vec![0; header.names];
        let (names, scopes) = reach
            .par_chunks_mut(NAMES_PER_CHUNK * count)
            .zip(info.par_chunks_mut(NAMES_PER_CHUNK * count))
            .zip(lengths.par_chunks_mut(NAMES_PER_CHUNK))
            .enumerate()
            .map(|(chunk, ((reach, info), lengths))| {
                let names = index.name_chunk(chunk)?;
                let mut scorer = NameScorer::new(alphabet, terms, lanes);
                let mut scopes = ScopeNames::default();
                let first = chunk * NAMES_PER_CHUNK;
                // Names that enclose others come first. Of those added by updates, all may.
                let is_scope = |position| {
                    let name = first + position;
                    name < header.scope_names || name >= header.sorted_names
                };
                let has_scopes = is_scope(0) || is_scope(NAMES_PER_CHUNK - 1);
                names.for_each(|position, shared, name| {
                    let info = &mut info[position * count..][..count];
                    let length =
                        scorer.score(shared, name, &mut reach[position * count..][..count], info);
                    lengths[position] = length.min(LONG_NAME) as u8;
                    if is_scope(position) {
                        scopes.rows.push(lengths[position]);
                        for info in info {
                            scopes.rows.extend(info.0.to_le_bytes());
                        }
                        scorer.append_codes(name, &mut scopes.rows);
                    }
                    if has_scopes {
                        scopes.ends.push(scopes.rows.len() as u32);
                    }
                    Ok(())
                })?;
                Ok((names, scopes))
            })
            .collect::<Decoded<Vec<(StringChunk, ScopeNames)>>>()?
            .into_iter()
            .unzip();
        Ok((
            Names(names),
            Self {
                reach,
                info,
                lengths,
                scopes,
            },
        ))
    }
}

/// Codes above this share a bit in `Term::present` and `Prefix`.
const MAX_CODE_BIT: u8 = 46;

fn code_bit(code: u8) -> u64 {
    1 << code.min(MAX_CODE_BIT)
}

/// Summary of the first bytes of a name, packed so that adding a byte takes three operations: the
/// number of codes in the low 16 bits, then whether a byte is not ASCII, then the code bits.
#[derive(Clone, Copy, Default)]
struct Prefix(u64);

impl Prefix {
    const LONGEST: usize = u16::MAX as usize;
    const NOT_ASCII: u64 = 1 << 16;
    const CODES: u32 = 17;

    /// What a byte adds.
    fn of(byte: u8, alphabet: &Alphabet) -> Self {
        if !byte.is_ascii() {
            return Self(Self::NOT_ASCII);
        }
        match alphabet.ascii(byte) {
            SEPARATOR => Self(0),
            code => Self(code_bit(code) << Self::CODES | 1),
        }
    }

    #[inline]
    fn add(self, byte: Self) -> Self {
        Self((self.0 | byte.0 & !1) + (byte.0 & 1))
    }

    fn length(self) -> usize {
        self.0 as u16 as usize
    }

    fn is_ascii(self) -> bool {
        self.0 & Self::NOT_ASCII == 0
    }

    fn present(self) -> u64 {
        self.0 >> Self::CODES
    }
}

/// Scores the names of a chunk in order, reusing what a name shares with the one before.
struct NameScorer<'a> {
    alphabet: &'a Alphabet,
    terms: &'a [Term],
    lanes: &'a [Lane],
    bytes: [Prefix; 256],
    /// Summary of every prefix of the name, starting with the empty one.
    prefixes: Vec<Prefix>,
    /// Canonical form of the name, if `canonical_known`.
    canonical: Canonical,
    canonical_known: bool,
    scratch: Scratch,
}

impl<'a> NameScorer<'a> {
    fn new(alphabet: &'a Alphabet, terms: &'a [Term], lanes: &'a [Lane]) -> Self {
        Self {
            alphabet,
            terms,
            lanes,
            bytes: std::array::from_fn(|byte| Prefix::of(byte as u8, alphabet)),
            prefixes: vec![Prefix::default()],
            canonical: Canonical::default(),
            canonical_known: false,
            scratch: Scratch::default(),
        }
    }

    /// `shared` is how many leading bytes the name has in common with the previous one. Returns the
    /// canonical length.
    fn score(
        &mut self,
        shared: usize,
        name: &[u8],
        reach: &mut [u8],
        info: &mut [NameInfo],
    ) -> usize {
        if self.prefixes.len() <= name.len() {
            self.prefixes.resize(name.len() + 1, Prefix::default());
        }
        let mut summary = self.prefixes[shared];
        for (byte, prefix) in name[shared..].iter().zip(&mut self.prefixes[shared + 1..]) {
            summary = summary.add(self.bytes[usize::from(*byte)]);
            *prefix = summary;
        }
        let (mut length, mut present) = (summary.length(), summary.present());
        // Plain names are read from their bytes, and only brought into canonical form if they
        // could match. Separators never equal a query character.
        let plain = summary.is_ascii() && name.len() <= Prefix::LONGEST;
        self.canonical_known = false;
        if !plain {
            self.read_canonical(name);
            let codes = &self.canonical.codes;
            length = codes.len();
            present = codes.iter().fold(0, |bits, code| bits | code_bit(*code));
        }
        let mut lane = usize::MAX;
        let mut state = 0;
        for (index, term) in self.terms.iter().enumerate() {
            // Terms of one lane follow each other.
            if term.lane != lane {
                lane = term.lane;
                let lane = &self.lanes[lane];
                let terms = self.terms[index..].iter();
                let terms = terms.take_while(|other| other.lane == term.lane);
                state = if present & lane.last == 0 {
                    lane.end
                } else if terms.clone().all(|term| term.last_two & !present != 0) {
                    // Every term gets as far as its last character, if at all.
                    terms.fold(0, |state, term| {
                        let suffix = u32::from(present & term.last != 0);
                        state | 1 << (term.shift + term.filter as u32 - suffix)
                    })
                } else if plain {
                    lane.backward(name.iter().rev().map(|byte| lane.bytes[usize::from(*byte)]))
                } else {
                    let codes = self.canonical.codes.iter().rev();
                    lane.backward(codes.map(|code| lane.codes[usize::from(*code)]))
                };
            }
            let missing = term.position(state);
            let (head, tail) = if plain && name.len() == length && length >= 2 {
                let code = |position: usize| self.alphabet.ascii(name[position]);
                term.straddles_ends([code(0), code(1)], [code(length - 2), code(length - 1)])
            } else if plain {
                let codes = name.iter().map(|byte| self.alphabet.ascii(*byte));
                term.straddles(codes.filter(|code| *code != SEPARATOR))
            } else {
                term.straddles(self.canonical.codes.iter().copied())
            };
            let query_length = term.codes.len();
            let may_be_typo = query_length >= TYPO_MINIMUM_LENGTH
                && query_length.abs_diff(length) <= TYPO_LIMIT
                && (term.present & !present).count_ones() as usize <= TYPO_LIMIT;
            let score = if missing == 0
                && query_length == 2
                && plain
                && name.len() == length
                && !self.contains_pair(name, &term.codes)
            {
                // Two characters have to be next to each other.
                0
            } else if missing == 0 && term.filter == query_length {
                self.read_canonical(name);
                contained_similarity(&term.codes, &self.canonical, &mut self.scratch)
            } else if missing == 0 || may_be_typo {
                self.read_canonical(name);
                similarity(&term.codes, &self.canonical, &mut self.scratch)
            } else {
                0
            };
            let suffix = (term.filter - missing) as u8;
            reach[index] = if score > 0 { suffix | SCORED } else { suffix };
            info[index] = NameInfo::new(score, head, tail);
        }
        length
    }

    /// Whether a name without separators contains two codes in a row.
    fn contains_pair(&self, name: &[u8], pair: &[u8]) -> bool {
        let code = |byte: u8| self.alphabet.ascii(byte);
        name.windows(2).fold(false, |found, window| {
            found | (code(window[0]) == pair[0]) & (code(window[1]) == pair[1])
        })
    }

    fn read_canonical(&mut self, name: &[u8]) {
        if !self.canonical_known {
            self.canonical.clear();
            self.canonical.append(name, self.alphabet);
            self.canonical_known = true;
        }
    }

    /// Codes of the name scored last. Characters that no term contains never matter to a scope's
    /// progress, so they are left out.
    fn append_codes(&self, name: &[u8], out: &mut Vec<u8>) {
        if self.canonical_known {
            let codes = self.canonical.codes.iter().copied();
            out.extend(codes.filter(|code| *code != OTHER));
        } else {
            let codes = name.iter().map(|byte| self.alphabet.ascii(*byte));
            out.extend(codes.filter(|code| *code != OTHER && *code != SEPARATOR));
        }
    }
}

impl Term {
    /// Whether an occurrence of the term in a qualified name could continue into a name from the
    /// left, and out of it to the right. Looks at two characters, so it can be wrong about "yes".
    fn straddles(&self, mut codes: impl DoubleEndedIterator<Item = u8> + Clone) -> (bool, bool) {
        let length = self.codes.len();
        let mut backwards = codes.clone().rev();
        let (Some(first), Some(last)) = (codes.next(), backwards.next()) else {
            return (true, true);
        };
        if length > 64 {
            return (true, true);
        }
        match (codes.next(), backwards.next()) {
            (Some(second), Some(before)) => self.straddles_ends([first, second], [before, last]),
            // Nothing is known about what comes next to a single character.
            _ => {
                let end = 1 << (length - 1);
                let own = self.positions[usize::from(first)];
                (own & !1 != 0, own & !end != 0)
            }
        }
    }

    /// `straddles` by the first two and the last two characters.
    #[inline]
    fn straddles_ends(&self, start: [u8; 2], end: [u8; 2]) -> (bool, bool) {
        let length = self.codes.len();
        if length > 64 {
            return (true, true);
        }
        let positions = |code: u8| self.positions[usize::from(code)];
        let last = 1 << (length - 1);
        let head = positions(start[0]) & !1 & (positions(start[1]) >> 1 | last);
        let tail = positions(end[1]) & !last & (positions(end[0]) << 1 | 1);
        (head != 0, tail != 0)
    }
}

/// Combined scores of a symbol over all terms.
#[derive(Clone, Copy, Default)]
struct Scores {
    covered: u32,
    exact: u32,
    total: u64,
}

impl Scores {
    fn add(&mut self, short: u32, qualified: u32) {
        let score = short.max(discounted(qualified));
        self.exact += u32::from(short == EXACT);
        self.covered += u32::from(score > 0);
        self.total += u64::from(score);
    }
}

/// Qualified-name matches rank slightly below equal matches of the short name.
fn discounted(qualified: u32) -> u32 {
    match qualified {
        EXACT => 9_900,
        score => score * 95 / 100,
    }
}

/// Scores symbols from their text, the slow and obviously correct way.
#[derive(Default)]
pub(super) struct TextScorer {
    name: Vec<u8>,
    short: Canonical,
    qualified: Canonical,
    scratch: Scratch,
}

impl TextScorer {
    /// `chain` lists the names of the enclosing scopes, outermost first.
    fn score(&mut self, engine: &Engine<'_>, name: u32, chain: &[u32]) -> Decoded<Scores> {
        let mut scores = Scores::default();
        self.for_each_term(engine, name, chain, |short, qualified| {
            scores.add(short, qualified);
        })?;
        Ok(scores)
    }

    /// The best undiscounted score of any single term, which names the match tier.
    pub(super) fn best_term(
        &mut self,
        engine: &Engine<'_>,
        name: u32,
        chain: &[u32],
    ) -> Decoded<u32> {
        let mut best = 0;
        self.for_each_term(engine, name, chain, |short, qualified| {
            best = best.max(short).max(qualified);
        })?;
        Ok(best)
    }

    fn for_each_term(
        &mut self,
        engine: &Engine<'_>,
        name: u32,
        chain: &[u32],
        mut visit: impl FnMut(u32, u32),
    ) -> Decoded<()> {
        self.qualify(engine, name, chain)?;
        for term in &engine.terms {
            let short = similarity(&term.codes, &self.short, &mut self.scratch);
            let qualified = if chain.is_empty() {
                0
            } else {
                similarity(&term.codes, &self.qualified, &mut self.scratch)
            };
            visit(short, qualified);
        }
        Ok(())
    }

    fn qualify(&mut self, engine: &Engine<'_>, name: u32, chain: &[u32]) -> Decoded<()> {
        self.short.clear();
        self.qualified.clear();
        for scope in chain {
            engine.names.get(*scope, &mut self.name)?;
            self.qualified.append(&self.name, &engine.alphabet);
        }
        engine.names.get(name, &mut self.name)?;
        self.short.append(&self.name, &engine.alphabet);
        if !chain.is_empty() {
            self.qualified.append(&self.name, &engine.alphabet);
        }
        Ok(())
    }
}

/// A match whose exact score is only worth computing if `bound` stays above the threshold.
struct Undecided {
    bound: u64,
    group: u64,
    file: u32,
    symbol: u32,
    name: u32,
    /// Start and length in the list of scope chains.
    chain: (u32, u32),
    kind: u8,
}

/// The best entries so far, at most one per group. Group 0 never collapses.
#[derive(Default)]
struct Best {
    entries: Vec<(Key, u64)>,
    /// Smallest key that still matters, once there are enough entries.
    minimum: Key,
}

impl Best {
    fn offer(&mut self, engine: &Engine<'_>, key: Key, group: impl FnOnce() -> u64) {
        if key < self.minimum {
            return;
        }
        self.entries.push((key, group()));
        if self.entries.len() >= engine.limit.saturating_mul(2).saturating_add(256) {
            self.shrink(engine);
        }
    }

    fn merge(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    /// Sorts, collapses, and drops what is past the limit.
    fn shrink(&mut self, engine: &Engine<'_>) {
        self.entries.sort_unstable_by_key(|entry| Reverse(*entry));
        let mut groups = HashSet::new();
        self.entries
            .retain(|(_, group)| *group == 0 || groups.insert(*group));
        self.entries.truncate(engine.limit);
        if self.entries.len() == engine.limit
            && let Some((last, _)) = self.entries.last()
        {
            self.minimum = *last;
            engine
                .threshold
                .fetch_max((*last >> 64) as u64, Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Copy)]
enum Goal<'a> {
    /// Collect the best matches.
    Best,
    /// Count matches of these groups, given with their rows.
    Count(&'a HashMap<u64, usize>),
}

/// An open scope.
struct Level {
    name: u32,
    namespace: bool,
    /// First level of the qualified name; a namespace's name already contains the outer ones.
    start: usize,
    /// Canonical length.
    length: usize,
    /// Group of the symbols directly inside, for `Collapse::Type`.
    group: Option<u64>,
    /// This level's entry in the list of scope chains.
    chain: Option<(u32, u32)>,
}

/// What one term knows about a scope.
#[derive(Clone, Copy, Default)]
struct TermState {
    progress: u8,
    /// `PREFIX`, `BOUNDARY`, `SUBSTRING`, or 0: how the scope contains the whole term.
    band: u32,
    /// Whether the term could begin in the scope and continue after it.
    tail: bool,
}

struct Worker<'a> {
    engine: &'a Engine<'a>,
    goal: Goal<'a>,
    /// Files of the current blob that pass the filter.
    files: Vec<u32>,
    separator: &'static str,
    /// Position of the next symbol in the blob.
    symbol: u32,
    /// Terms a symbol has to match to be of interest. Rises once the result list is full.
    needed_terms: usize,
    levels: Vec<Level>,
    /// One per term for every level.
    states: Vec<TermState>,
    /// What a name has to reach in the current scope, by term.
    needs: [u8; MAX_TABLE_TERMS],
    /// Canonical length of the current scope, or `usize::MAX` outside of any.
    scope_length: usize,
    /// The namespace entered last and its states. Neighbouring files mostly repeat it.
    namespace: Option<(u32, usize)>,
    namespace_states: Vec<TermState>,
    best: Best,
    undecided: Vec<Undecided>,
    chains: Vec<u32>,
    counts: HashMap<usize, usize>,
    declarations: HashMap<usize, Key>,
    text: TextScorer,
    buffer: Vec<u8>,
}

/// Outcome of scoring a symbol from tables alone.
struct Estimate {
    /// Coverage is exact; the total is an upper bound unless `exact`.
    scores: Scores,
    exact: bool,
}

impl<'a> Worker<'a> {
    fn new(engine: &'a Engine<'a>, goal: Goal<'a>) -> Self {
        Self {
            engine,
            goal,
            files: Vec::new(),
            separator: ".",
            symbol: 0,
            needed_terms: 1,
            levels: Vec::new(),
            states: Vec::new(),
            needs: [SCORED; MAX_TABLE_TERMS],
            scope_length: usize::MAX,
            namespace: None,
            namespace_states: Vec::new(),
            best: Best::default(),
            undecided: Vec::new(),
            chains: Vec::new(),
            counts: HashMap::new(),
            declarations: HashMap::new(),
            text: TextScorer::default(),
            buffer: Vec::new(),
        }
    }

    fn add_file(&mut self, file: u32) {
        if self.engine.files.is_searched(file) {
            self.files.push(file);
        }
    }

    /// Names of the open scopes that make up the qualified name, as an entry in `chains`.
    fn chain(&mut self) -> (u32, u32) {
        let Some(top) = self.levels.last() else {
            return (0, 0);
        };
        if let Some(chain) = top.chain {
            return chain;
        }
        let start = self.chains.len();
        let names = self.levels[top.start..].iter().map(|level| level.name);
        self.chains.extend(names);
        let chain = (start as u32, (self.chains.len() - start) as u32);
        if let Some(top) = self.levels.last_mut() {
            top.chain = Some(chain);
        }
        chain
    }

    fn score_text(&mut self, name: u32, qualified: bool) -> Decoded<Scores> {
        let (start, length) = if qualified { self.chain() } else { (0, 0) };
        let chain = &self.chains[start as usize..][..length as usize];
        self.text.score(self.engine, name, chain)
    }

    /// Scores a symbol without reading text where possible. `qualified` is false if the qualified
    /// name equals the name.
    fn estimate(&mut self, table: &NameTable, name: u32, qualified: bool) -> Decoded<Estimate> {
        let terms = &self.engine.terms;
        let first = name as usize * terms.len();
        let info = &table.info[first..][..terms.len()];
        let reach = &table.reach[first..][..terms.len()];
        let name_length = usize::from(table.lengths[name as usize]);
        let mut scores = Scores::default();
        let mut exact = true;
        let Some(level) = self.levels.last().filter(|_| qualified) else {
            for info in info {
                scores.add(info.score(), 0);
            }
            return Ok(Estimate { scores, exact });
        };
        let states = &self.states[self.states.len() - terms.len()..];
        let length = level.length + name_length;
        for (((term, info), reach), state) in terms.iter().zip(info).zip(reach).zip(states) {
            let query_length = term.codes.len();
            let short = info.score();
            // Inside the scope, or inside the name, whose start is a word boundary here.
            let band = state.band.max(match short {
                BOUNDARY.. if query_length >= 2 => BOUNDARY,
                SUBSTRING..BOUNDARY => SUBSTRING,
                _ => 0,
            });
            let suffix = reach & !SCORED;
            let contains = usize::from(state.progress + suffix) >= term.filter;
            let straddles = state.tail && info.head() && state.band < BOUNDARY;
            let filtered_in_part = query_length > term.filter && band == 0;
            if level.length == 0
                || name_length == LONG_NAME
                || contains && (straddles || filtered_in_part)
            {
                return Ok(Estimate {
                    scores: self.score_text(name, true)?,
                    exact: true,
                });
            }
            if band > 0 {
                let qualified = if length == query_length {
                    // The scope is the term, and the name holds no letters or digits.
                    EXACT
                } else {
                    band + closeness(query_length, length, 900)
                };
                scores.add(short, qualified);
            } else if contains && query_length >= SUBSEQUENCE_MINIMUM_LENGTH {
                let bound = subsequence_bound(query_length, length);
                exact &= short >= discounted(bound);
                scores.add(short, bound);
            } else if query_length >= TYPO_MINIMUM_LENGTH
                && query_length.abs_diff(length) <= TYPO_LIMIT
            {
                return Ok(Estimate {
                    scores: self.score_text(name, true)?,
                    exact: true,
                });
            } else {
                scores.add(short, 0);
            }
        }
        Ok(Estimate { scores, exact })
    }

    /// Identifies the row a symbol collapses into; 0 for a row of its own. Hashes stand in for the
    /// text: even among a million groups, two are equal by chance once in 10^7 queries.
    fn group(&mut self, repository: u32, name: u32, namespace: bool) -> Decoded<u64> {
        let hash = |kind: u8, text: &[u8]| {
            let mut hasher = DefaultHasher::new();
            (kind, repository, text).hash(&mut hasher);
            hasher.finish().max(1)
        };
        match self.engine.collapse {
            Collapse::Repository => Ok(u64::from(repository) + 1),
            // One namespace declared across many files is one concept, not many hits.
            _ if namespace => {
                self.engine.names.get(name, &mut self.buffer)?;
                self.buffer.make_ascii_lowercase();
                Ok(hash(0, &self.buffer))
            }
            Collapse::None => Ok(0),
            Collapse::Type => {
                let inside_type = self.levels.last().is_some_and(|level| !level.namespace);
                // Several files of different repositories can share this blob.
                let cacheable = inside_type && self.files.len() == 1;
                if cacheable && let Some(group) = self.levels.last().and_then(|level| level.group) {
                    return Ok(group);
                }
                let start = self.levels.last().map_or(0, |level| level.start);
                let scopes = self.levels[start..].iter().map(|level| level.name);
                let own = (!inside_type).then_some(name);
                let mut text = Vec::new();
                for name in scopes.chain(own) {
                    if !text.is_empty() {
                        text.extend_from_slice(self.separator.as_bytes());
                    }
                    self.engine.names.get(name, &mut self.buffer)?;
                    text.extend_from_slice(&self.buffer);
                }
                let group = hash(1, &text);
                if cacheable && let Some(level) = self.levels.last_mut() {
                    level.group = Some(group);
                }
                Ok(group)
            }
        }
    }

    fn consider(&mut self, kind: u8, name: u32, namespace: bool) -> Decoded<()> {
        let engine = self.engine;
        let Estimate { scores, exact } = match &engine.table {
            Some(table) => self.estimate(table, name, !namespace)?,
            None => Estimate {
                scores: self.score_text(name, !namespace)?,
                exact: true,
            },
        };
        if scores.covered == 0 {
            return Ok(());
        }
        for index in 0..self.files.len() {
            let file = self.files[index];
            // Usually that is enough to tell, without looking at the path.
            if engine.rank(scores, kind, MAX_FILE_KEY) < engine.threshold.load(Ordering::Relaxed) {
                break;
            }
            let rank = engine.rank(scores, kind, engine.files.key(file)?);
            if rank < engine.threshold.load(Ordering::Relaxed) {
                continue;
            }
            let key = full_key(rank, file, self.symbol);
            if key < self.best.minimum {
                continue;
            }
            let group = match engine.collapse {
                Collapse::None if !namespace => 0,
                _ => self.group(engine.index.repository_of(file), name, namespace)?,
            };
            if exact {
                self.best.offer(engine, key, || group);
                continue;
            }
            let chain = self.chain();
            self.undecided.push(Undecided {
                bound: rank,
                group,
                file,
                symbol: self.symbol,
                name,
                chain,
                kind,
            });
        }
        if self.undecided.len() >= MAX_UNDECIDED {
            let undecided = std::mem::take(&mut self.undecided);
            engine.decide(undecided, &self.chains, &mut self.best)?;
        }
        Ok(())
    }

    fn count(
        &mut self,
        groups: &HashMap<u64, usize>,
        kind: u8,
        name: u32,
        namespace: bool,
    ) -> Decoded<()> {
        let mut covered = None;
        for index in 0..self.files.len() {
            let file = self.files[index];
            let group = self.group(self.engine.index.repository_of(file), name, namespace)?;
            let Some(row) = groups.get(&group).copied() else {
                continue;
            };
            let covered = match covered {
                Some(covered) => covered,
                None => {
                    let scores = match &self.engine.table {
                        Some(table) => self.estimate(table, name, !namespace)?.scores,
                        None => self.score_text(name, !namespace)?,
                    };
                    *covered.insert(scores.covered > 0)
                }
            };
            if !covered {
                return Ok(());
            }
            *self.counts.entry(row).or_default() += 1;
            let in_type = self.levels.last().is_some_and(|level| !level.namespace);
            if !namespace && !in_type {
                // The type's own declaration. There are few, so score them properly.
                let scores = self.score_text(name, true)?;
                let file_key = self.engine.files.key(file)?;
                let rank = self.engine.rank(scores, kind, file_key);
                let key = full_key(rank, file, self.symbol);
                let best = self.declarations.entry(row).or_insert(key);
                *best = key.max(*best);
            }
        }
        Ok(())
    }
}

impl BlobVisitor for Worker<'_> {
    fn enter(&mut self, name: u32, namespace: bool, _: bool) -> Decoded<()> {
        let engine = self.engine;
        let depth = self.levels.len();
        let outer = self.levels.last().filter(|_| !namespace);
        let mut level = Level {
            name,
            namespace,
            start: outer.map_or(depth, |outer| outer.start),
            length: outer.map_or(0, |outer| outer.length),
            group: None,
            chain: None,
        };
        let Some(table) = &engine.table else {
            self.levels.push(level);
            return Ok(());
        };
        if namespace
            && let Some((known, length)) = self.namespace
            && known == name
        {
            level.length = length;
            self.levels.push(level);
            self.states.extend_from_slice(&self.namespace_states);
            self.update_needs();
            return Ok(());
        }
        let count = engine.terms.len();
        let row = table
            .scope(name)
            .ok_or(CorruptIndex("name does not enclose symbols"))?;
        let mut unclear = false;
        let has_outer = outer.is_some();
        let (name_length, row) = (usize::from(row[0]), &row[1..]);
        let (infos, codes) = row.split_at(count * INFO_BYTES);
        let mut progress = 0;
        for (index, term) in engine.terms.iter().enumerate() {
            let info = NameInfo::from_row(&infos[index * INFO_BYTES..]);
            let outer = if has_outer {
                self.states[(depth - 1) * count + index]
            } else {
                TermState::default()
            };
            if term.shift == 0 {
                // First term of a lane: advance all of them.
                let terms = engine.terms[index..]
                    .iter()
                    .take_while(|t| t.lane == term.lane);
                let start = terms.enumerate().fold(0, |state, (offset, term)| {
                    let progress = match has_outer {
                        true => self.states[(depth - 1) * count + index + offset].progress,
                        false => 0,
                    };
                    state | 1 << (term.shift + u32::from(progress))
                });
                progress = engine.lanes[term.lane].forward(start, codes);
            }
            let inner = match info.score() {
                PREFIX.. if !has_outer => PREFIX,
                BOUNDARY.. if term.codes.len() >= 2 => BOUNDARY,
                SUBSTRING..BOUNDARY => SUBSTRING,
                _ => 0,
            };
            unclear |= name_length == LONG_NAME
                || has_outer
                    && (level.length == 0 || outer.tail && info.head() && outer.band < BOUNDARY);
            self.states.push(TermState {
                progress: term.position(progress) as u8,
                band: outer.band.max(inner),
                tail: info.tail(),
            });
        }
        level.length += name_length;
        self.levels.push(level);
        if unclear {
            self.inspect_scope()?;
        }
        if namespace && let Some(level) = self.levels.last() {
            self.namespace = Some((name, level.length));
            self.namespace_states.clear();
            self.namespace_states
                .extend_from_slice(&self.states[depth * count..]);
        }
        self.update_needs();
        Ok(())
    }

    fn leave(&mut self, levels: usize) -> Decoded<()> {
        // The walk never leaves more levels than it entered.
        let depth = self.levels.len() - levels;
        self.levels.truncate(depth);
        if self.engine.table.is_some() {
            self.states.truncate(depth * self.engine.terms.len());
            self.update_needs();
        }
        Ok(())
    }

    #[inline]
    fn symbol(&mut self, kind: u8, name: u32) -> Decoded<()> {
        let engine = self.engine;
        let candidate = match &engine.table {
            Some(table) if self.may_be_typo(table, name) => true,
            Some(table) => {
                let count = engine.terms.len();
                let first = name as usize * count;
                match table.reach.get(first..first + count) {
                    Some([reach]) => *reach >= self.needs[0],
                    Some(reach) => {
                        let reached = reach.iter().zip(&self.needs);
                        let reached = reached.filter(|(reach, need)| reach >= need).count();
                        reached >= self.needed_terms
                    }
                    None => false,
                }
            }
            None => (name as usize) < engine.index.header.names,
        };
        if candidate && engine.kinds[usize::from(kind)].0 {
            let namespace = Some(kind) == engine.namespace_kind;
            match self.goal {
                Goal::Best => self.consider(kind, name, namespace)?,
                Goal::Count(groups) => self.count(groups, kind, name, namespace)?,
            }
        }
        self.symbol += 1;
        Ok(())
    }
}

impl Worker<'_> {
    /// Whether the qualified name has the length of a typo match, which no other test covers.
    #[inline]
    fn may_be_typo(&self, table: &NameTable, name: u32) -> bool {
        let lengths = &self.engine.typo_lengths;
        self.scope_length < lengths.end
            && table.lengths.get(name as usize).is_some_and(|length| {
                let length = usize::from(*length);
                length == LONG_NAME || lengths.contains(&(self.scope_length + length))
            })
    }

    /// To be called whenever the innermost scope is another one.
    fn update_needs(&mut self) {
        let engine = self.engine;
        let Some(level) = self.levels.last() else {
            self.needs = [SCORED; MAX_TABLE_TERMS];
            self.scope_length = usize::MAX;
            return;
        };
        self.scope_length = level.length;
        if engine.table.is_none() || level.length == 0 {
            self.needs = [0; MAX_TABLE_TERMS];
            return;
        }
        let states = &self.states[self.states.len() - engine.terms.len()..];
        for ((need, state), term) in self.needs.iter_mut().zip(states).zip(&engine.terms) {
            *need = (term.filter as u8).saturating_sub(state.progress);
        }
    }

    /// Recomputes length and bands of the innermost scope from its text, for the rare scopes where
    /// a term might straddle two names.
    fn inspect_scope(&mut self) -> Decoded<()> {
        let engine = self.engine;
        let (start, length) = self.chain();
        let chain = self.chains[start as usize..][..length as usize].to_vec();
        let Some((name, outer)) = chain.split_last() else {
            return Ok(());
        };
        self.text.qualify(engine, *name, outer)?;
        let canonical = if outer.is_empty() {
            &self.text.short
        } else {
            &self.text.qualified
        };
        let first = self.states.len() - engine.terms.len();
        for (state, term) in self.states[first..].iter_mut().zip(&engine.terms) {
            let score = similarity(&term.codes, canonical, &mut self.text.scratch);
            state.band = match score {
                PREFIX.. => PREFIX,
                BOUNDARY.. => BOUNDARY,
                SUBSTRING.. => SUBSTRING,
                _ => 0,
            };
            state.tail = true;
        }
        if let Some(level) = self.levels.last_mut() {
            level.length = canonical.codes.len();
        }
        Ok(())
    }
}
