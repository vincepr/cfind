//! Query semantics and presentation of results. `engine` finds the best matches, `score` rates one
//! name, and `files` rates locations.

mod engine;
mod files;
#[cfg(test)]
mod oracle;
mod score;

use std::{
    collections::HashMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rayon::prelude::*;
use regex::Regex;

use self::{
    engine::{Engine, Hit, Query, TextScorer, location},
    files::FileKeys,
};
use crate::{
    CollapsedResult, SearchResult,
    git::{remote_branch_file_url, remote_file_url},
    index::{CorruptIndex, DecodedBlob, Index},
};

/// Everything a search needs besides the query itself.
#[derive(Debug, Clone, Copy)]
pub struct SearchOptions<'a> {
    /// Directory results are ranked relative to.
    pub from: &'a Path,
    pub limit: usize,
    /// Regex over repository-relative paths.
    pub path_filter: Option<&'a str>,
    pub symbol_kind: Option<&'a str>,
    pub annotate_git_state: bool,
    pub collapse: Collapse,
}

impl<'a> SearchOptions<'a> {
    pub fn new(from: &'a Path, limit: usize) -> Self {
        Self {
            from,
            limit,
            path_filter: None,
            symbol_kind: None,
            annotate_git_state: false,
            collapse: Collapse::None,
        }
    }
}

/// Every match on its own row, for callers that do not need collapsing.
pub fn search(index: &Index, query: &str, from: &Path, limit: usize) -> Result<Vec<SearchResult>> {
    Ok(
        collapsed_search(index, &[query.to_owned()], SearchOptions::new(from, limit))?
            .into_iter()
            .map(|result| result.representative)
            .collect(),
    )
}

/// How many symbols one printed row stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collapse {
    /// Every match on its own row.
    None,
    /// One row per declaring type, so members fold into the type they live in.
    Type,
    /// One row per repository, so a query surveys the whole tree.
    Repository,
}

/// Ranks every match, then folds the ranked list to the requested granularity. Fails with
/// `CorruptIndex` if the index turns out to be damaged.
pub fn collapsed_search(
    index: &Index,
    query_parts: &[String],
    options: SearchOptions<'_>,
) -> Result<Vec<CollapsedResult>> {
    search_index(index, query_parts, options, false)
}

/// `exhaustive` scores every symbol from its text instead of taking shortcuts.
fn search_index(
    index: &Index,
    query_parts: &[String],
    options: SearchOptions<'_>,
    exhaustive: bool,
) -> Result<Vec<CollapsedResult>> {
    let terms = query_terms(query_parts)?;
    if options.limit == 0 {
        return Ok(Vec::new());
    }
    let path_filter = options
        .path_filter
        .map(Regex::new)
        .transpose()
        .context("invalid --filter regex")?;
    let mut engine = Engine::new(
        index,
        &Query {
            terms: &terms,
            kind: options.symbol_kind,
            collapse: options.collapse,
            limit: options.limit,
        },
        || FileKeys::new(index, options.from, path_filter.as_ref()),
        exhaustive,
    )?;
    let hits = engine.run()?;
    Ok(present(index, &engine, &hits, options.annotate_git_state)?)
}

/// What a printed row needs from the symbol chunks.
struct Row {
    symbol: crate::Symbol,
    score: u32,
}

/// Turns hits into results. Only here are names, paths, lines, and links put together.
fn present(
    index: &Index,
    engine: &Engine<'_>,
    hits: &[Hit],
    annotate_git_state: bool,
) -> std::result::Result<Vec<CollapsedResult>, CorruptIndex> {
    let keys = hits
        .iter()
        .flat_map(|hit| [Some(hit.key), hit.best])
        .flatten()
        .collect::<Vec<_>>();
    // Chunks are decoded whole, so visit each one once.
    let mut by_chunk: HashMap<usize, HashMap<u32, Vec<(u32, u128)>>> = HashMap::new();
    for key in keys {
        let (file, symbol) = location(key);
        let blob = engine.blobs.blob_of_file[file as usize];
        by_chunk
            .entry(index.chunk_of_blob(blob))
            .or_default()
            .entry(blob)
            .or_default()
            .push((symbol, key));
    }
    let rows = by_chunk
        .into_par_iter()
        .map(|(chunk, blobs)| {
            let mut rows = Vec::new();
            let mut scorer = TextScorer::default();
            index.decode_blobs(
                &engine.blobs,
                chunk,
                |blob| blobs.contains_key(&(blob as u32)),
                |blob, decoded| {
                    for &(symbol, key) in &blobs[&(blob as u32)] {
                        let row = Row {
                            symbol: index.symbol(&engine.names, &decoded, symbol as usize)?,
                            score: best_term(index, engine, &mut scorer, &decoded, symbol)?,
                        };
                        rows.push((key, row));
                    }
                    Ok::<_, CorruptIndex>(())
                },
            )?;
            Ok(rows)
        })
        .collect::<std::result::Result<Vec<_>, CorruptIndex>>()?
        .into_iter()
        .flatten()
        .collect::<HashMap<_, _>>();
    let mut files = hits
        .iter()
        .map(|hit| location(hit.key).0)
        .collect::<Vec<_>>();
    files.sort_unstable();
    files.dedup();
    let paths = index.paths(&files)?;

    hits.iter()
        .map(|hit| {
            const MISSING: CorruptIndex = CorruptIndex("a listed symbol is missing");
            let row = rows.get(&hit.key).ok_or(MISSING)?;
            let best = hit
                .best
                .and_then(|best| rows.get(&best))
                .map_or(0, |best| best.score);
            let file = location(hit.key).0;
            let position = files.binary_search(&file).map_err(|_| MISSING)?;
            let path = &paths[position];
            let repository = &index.repositories()[index.repository_of(file) as usize];
            let remote = repository.remote.as_deref();
            let symbol = row.symbol.clone();
            Ok(CollapsedResult {
                match_count: hit.matches,
                representative: SearchResult {
                    match_score: row.score.max(best) as u16,
                    local_path: Path::new(&repository.root).join(path),
                    relative_path: path.clone(),
                    remote_url: repository.branch.as_deref().and_then(|branch| {
                        remote_branch_file_url(remote, branch, path, symbol.start_line)
                    }),
                    commit_url: remote_file_url(
                        remote,
                        &repository.revision,
                        path,
                        symbol.start_line,
                        symbol.end_line,
                    ),
                    git_state: annotate_git_state
                        .then(|| {
                            git_state(
                                remote,
                                repository.origin_branch.as_deref(),
                                repository.current_branch.as_deref(),
                                repository.last_fetch_at,
                            )
                        })
                        .flatten(),
                    name: symbol.name,
                    qualified_name: symbol.qualified_name,
                    kind: symbol.kind,
                    namespace: symbol.namespace,
                    parent: symbol.parent,
                    start_line: symbol.start_line,
                    end_line: symbol.end_line,
                },
            })
        })
        .collect()
}

/// The reported tier describes the best single term, before the qualified-name discount and the
/// multi-term average that ranking uses - averaging an exact hit with a miss names no real band.
fn best_term(
    index: &Index,
    engine: &Engine<'_>,
    scorer: &mut TextScorer,
    blob: &DecodedBlob,
    symbol: u32,
) -> std::result::Result<u32, CorruptIndex> {
    let symbol = blob
        .symbols
        .get(symbol as usize)
        .ok_or(CorruptIndex("symbol number out of range"))?;
    let is_namespace = Some(symbol.kind) == index.header.namespace_kind();
    let chain = blob.chain(symbol.scope.filter(|_| !is_namespace));
    scorer.best_term(engine, symbol.name, &chain)
}

/// How far the local checkout can be trusted: fetch age in whole days, plus the
/// branch when it is not the repository's default. Repositories without an
/// origin remote have nothing to be measured against and get no marker.
fn git_state(
    remote: Option<&str>,
    origin_branch: Option<&str>,
    current_branch: Option<&str>,
    last_fetch_at: Option<u64>,
) -> Option<String> {
    remote?;
    let fetch = match last_fetch_at {
        Some(fetched_at) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(fetched_at, |duration| duration.as_secs());
            format!("fetch:{}d", now.saturating_sub(fetched_at) / (24 * 60 * 60))
        }
        None => "fetch:?".to_owned(),
    };
    let branch = match (current_branch, origin_branch) {
        (Some(current), Some(origin)) if current == origin => String::new(),
        (Some(current), Some(_)) => format!("  branch:{current}"),
        _ => "  branch:?".to_owned(),
    };
    Some(format!("{fetch}{branch}"))
}

/// Word for the score band `canonical_similarity` produced, so callers never
/// have to know the scale.
pub fn match_tier(score: u16) -> &'static str {
    match score {
        10_000 => "exact",
        9_000..=9_999 => "prefix",
        7_000..=8_999 => "substring",
        6_000..=6_999 => "abbrev",
        5_000..=5_999 => "typo",
        _ => "weak",
    }
}

/// Equally scored declarations answer "where does this live" best from the outside in.
fn kind_rank(kind: &str) -> u8 {
    match kind {
        "namespace" => 0,
        "class" | "struct" | "interface" | "enum" | "record" | "trait" | "type" | "delegate" => 1,
        _ => 2,
    }
}

pub fn query_terms(query_parts: &[String]) -> Result<Vec<String>> {
    let terms = query_parts
        .iter()
        .flat_map(|part| part.split_whitespace())
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if query_parts.iter().all(|part| part.trim().is_empty()) {
        anyhow::bail!("search query cannot be empty");
    }
    if terms.is_empty() {
        anyhow::bail!("search query must contain a letter or number");
    }
    Ok(terms)
}

pub fn canonical_search_origin(path: &Path) -> Result<std::path::PathBuf> {
    path.canonicalize()
        .with_context(|| format!("search origin does not exist: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::{
        oracle,
        score::{Alphabet, Canonical, Scratch, similarity},
        *,
    };
    use crate::{
        Symbol,
        index::{IndexBuilder, IndexMetadata, SourceEntry, StoredRepository, content_stamp},
    };
    use strsim::osa_distance;

    /// Scores with the engine's scorer, checking it against the reference on the way.
    fn name_similarity(query: &str, candidate: &str) -> u32 {
        let (alphabet, terms) = Alphabet::new(&[query.to_owned()]).unwrap();
        let mut canonical = Canonical::default();
        canonical.append(candidate.as_bytes(), &alphabet);
        let score = similarity(&terms[0], &canonical, &mut Scratch::default());
        assert_eq!(
            score,
            oracle::name_similarity(query, candidate),
            "{query:?} in {candidate:?}"
        );
        score
    }

    /// Deterministic pseudo-random numbers (SplitMix64), so that failures can be repeated.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = self.0;
            value = (value ^ value >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ value >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((value ^ value >> 31) % limit as u64) as usize
        }

        fn pick<'t>(&mut self, options: &[&'t str]) -> &'t str {
            options[self.below(options.len())]
        }

        /// Few distinct parts, so that matches straddling two names are common.
        fn name(&mut self) -> String {
            const PARTS: [&str; 30] = [
                "Data",
                "base",
                "Base",
                "Context",
                "Con",
                "text",
                "Db",
                "Ctx",
                "Order",
                "Service",
                "I",
                "A",
                "a",
                "b",
                "ab",
                "AB",
                "16",
                "2",
                "_",
                "__",
                "$",
                "\u{dc}ber",
                "pr\u{fc}f",
                "\u{130}x",
                "\u{df}",
                "er",
                "Ser",
                "ice",
                "aaa",
                "xX",
            ];
            let mut name = String::new();
            for _ in 0..1 + self.below(4) {
                name.push_str(self.pick(&PARTS));
            }
            if self.below(60) == 0 {
                name = name.repeat(90);
            }
            name
        }

        fn query(&mut self) -> String {
            let mut characters = self.name().chars().collect::<Vec<_>>();
            if self.below(2) == 0 {
                characters.extend(self.name().chars());
            }
            for _ in 0..self.below(3) {
                let position = self.below(characters.len());
                match self.below(3) {
                    0 if characters.len() > 1 => {
                        characters.remove(position);
                    }
                    1 if position > 0 => characters.swap(position - 1, position),
                    _ => characters.insert(position, 'e'),
                }
            }
            if self.below(3) == 0
                || !characters
                    .iter()
                    .any(|character| character.is_alphanumeric())
            {
                characters.push(['a', 'e', '1'][self.below(3)]);
            }
            characters[self.below(characters.len().min(3))..]
                .iter()
                .collect()
        }

        /// Symbols of one file as the parser would report them.
        fn symbols(&mut self) -> Vec<Symbol> {
            let separator = self.pick(&[".", ".", "::"]);
            let mut symbols = Vec::new();
            let mut line = 1;
            let mut namespace: Option<String> = None;
            let mut open: Vec<String> = Vec::new();
            for _ in 0..self.below(14) {
                line += self.below(4);
                if self.below(5) == 0 && open.is_empty() {
                    let mut name = self.name();
                    if let Some(outer) = namespace.as_ref().filter(|_| self.below(2) == 0) {
                        name = format!("{outer}.{name}");
                    }
                    symbols.push(Symbol {
                        start_line: line,
                        end_line: line + self.below(30),
                        ..symbol(&name, &name, "namespace")
                    });
                    namespace = (self.below(6) > 0).then_some(name);
                    continue;
                }
                open.truncate(open.len() - self.below(open.len() + 1));
                let name = match open.last() {
                    Some(parent) if self.below(4) == 0 => parent.clone(),
                    _ => self.name(),
                };
                let mut parts = Vec::from_iter(namespace.clone());
                parts.extend(open.iter().cloned());
                parts.push(name.clone());
                symbols.push(Symbol {
                    qualified_name: parts.join(separator),
                    namespace: namespace.clone(),
                    parent: open.last().cloned(),
                    start_line: line,
                    end_line: line + self.below(9),
                    ..symbol(&name, &name, self.pick(&["class", "method", "property"]))
                });
                if self.below(3) > 0 {
                    open.push(name);
                }
            }
            symbols
        }
    }

    #[test]
    fn scores_equal_the_reference_for_random_names() {
        let mut random = Random(1);
        for _ in 0..6_000 {
            let candidate = random.name() + &random.name();
            name_similarity(&random.query(), &candidate);
            // Near misses exercise the typo band, which random pairs rarely reach.
            let mut typo = candidate.chars().collect::<Vec<_>>();
            for _ in 0..1 + random.below(3) {
                let position = random.below(typo.len());
                let other = random.below(typo.len());
                match random.below(3) {
                    0 => typo[position] = 'q',
                    1 if typo.len() > 1 => {
                        typo.remove(position);
                    }
                    _ => typo.swap(position, other.min(position + 1)),
                }
            }
            let typo = typo.into_iter().collect::<String>();
            if typo.chars().any(char::is_alphanumeric) {
                name_similarity(&typo, &candidate);
            }
        }
    }

    #[test]
    fn results_equal_the_reference_for_random_indexes() {
        let mut matching = 0;
        for seed in 0..40 {
            let mut random = Random(seed);
            let mut files: Files = Vec::new();
            for repository in ["/code/a", "/code/a-b", "/code/a/nested", "/code/c"] {
                let repository = StoredRepository {
                    root: repository.to_owned(),
                    remote: Some("git@github.com:acme/shop.git".to_owned()),
                    branch: Some("main".to_owned()),
                    revision: "abc".to_owned(),
                    ..StoredRepository::default()
                };
                for file in 0..random.below(12) {
                    let directory = random.pick(&["", "src/", "src/tests/", "a.b/", "a/"]);
                    let suffix = random.pick(&["", "Test", "\u{e4}"]);
                    let symbols = match files.last() {
                        // Identical files share their symbols in the index.
                        Some((_, _, symbols)) if random.below(4) == 0 => symbols.clone(),
                        _ => random.symbols(),
                    };
                    let path = format!("{directory}File{file}{suffix}.cs");
                    files.push((repository.clone(), path, symbols));
                }
            }
            let index = if random.below(2) == 0 {
                build(&files)
            } else {
                // Arrive at the same files by two updates.
                let mut index = None;
                for _ in 0..2 {
                    let mut others = files.clone();
                    others.retain(|_| random.below(5) > 0);
                    for (_, _, symbols) in &mut others {
                        if random.below(3) == 0 {
                            *symbols = random.symbols();
                        }
                    }
                    index = Some(build_from(&others, index));
                }
                build_from(&files, index)
            };
            files.sort_by_key(|(repository, path, _)| Path::new(&repository.root).join(path));
            for _ in 0..30 {
                let query = (0..1 + random.below(3))
                    .map(|_| random.query())
                    .collect::<Vec<_>>();
                let from = random.pick(&["/code", "/code/a/src", "/code/c", "/", "/code/a/nested"]);
                let options = SearchOptions {
                    path_filter: [None, None, Some("^src/"), Some("Test")][random.below(4)],
                    symbol_kind: [None, None, Some("method"), Some("namespace")][random.below(4)],
                    collapse: [Collapse::None, Collapse::Type, Collapse::Repository]
                        [random.below(3)],
                    ..SearchOptions::new(Path::new(from), [1, 2, 7, 1000][random.below(4)])
                };
                if query_terms(&query).is_err() {
                    continue;
                }
                let expected = oracle::search(&files, &query, options);
                matching += usize::from(!expected.is_empty());
                for exhaustive in [false, true] {
                    let found = search_index(&index, &query, options, exhaustive).unwrap();
                    let rows = |results: &[CollapsedResult]| {
                        let rows = results.iter().map(|result| format!("{result:?}"));
                        rows.collect::<Vec<_>>()
                    };
                    let (found, expected) = (rows(&found), rows(&expected));
                    let differs = (0..found.len().max(expected.len()))
                        .find(|row| found.get(*row) != expected.get(*row));
                    if let Some(row) = differs {
                        panic!(
                            "seed {seed}, exhaustive {exhaustive}, {query:?}, {options:?}, row \
                             {row}:\n{:?}\n{:?}",
                            found.get(row),
                            expected.get(row)
                        );
                    }
                }
            }
        }
        assert!(matching > 400, "only {matching} queries matched anything");
    }

    #[test]
    fn names_without_letters_leave_the_scope_as_an_exact_match() {
        let repository = StoredRepository::default();
        let symbols = vec![
            symbol("Acme", "Acme", "namespace"),
            symbol("__", "Acme.__", "class"),
        ];
        let index = build(&vec![(repository, "a.cs".to_owned(), symbols)]);
        let options = SearchOptions::new(Path::new("/work"), 10);
        for exhaustive in [false, true] {
            let results = search_index(&index, &["acme".to_owned()], options, exhaustive).unwrap();
            let scores = results.iter().map(|result| {
                let result = &result.representative;
                (result.name.as_str(), match_tier(result.match_score))
            });
            assert!(scores.eq([("Acme", "exact"), ("__", "exact")]));
        }
    }

    #[test]
    fn long_queries_are_searched_without_tables() {
        let index = search_fixture();
        let query = vec!["Widget".to_owned(); 40];
        let results =
            collapsed_search(&index, &query, SearchOptions::new(Path::new("/work"), 1)).unwrap();
        assert_eq!(results[0].representative.name, "Widget");
    }

    #[test]
    fn matching_uses_explainable_score_tiers() {
        let exact = name_similarity("DatabaseContext", "DatabaseContext");
        let prefix = name_similarity("Database", "DatabaseContext");
        let boundary_substring = name_similarity("Context", "DatabaseContext");
        let ordinary_substring = name_similarity("base", "DatabaseContext");
        let abbreviation = name_similarity("DbCtx", "DatabaseContext");
        let typo = name_similarity("DatabsaeContext", "DatabaseContext");

        assert_eq!(exact, 10_000);
        assert!((9_000..10_000).contains(&prefix));
        assert!((8_000..9_000).contains(&boundary_substring));
        assert!((7_000..8_000).contains(&ordinary_substring));
        assert!((6_000..7_000).contains(&abbreviation));
        assert!((5_000..6_000).contains(&typo));
        assert!(exact > prefix);
        assert!(prefix > boundary_substring);
        assert!(boundary_substring > ordinary_substring);
        assert!(ordinary_substring > abbreviation);
        assert!(abbreviation > typo);
    }

    #[test]
    fn subsequence_matches_rank_by_alignment_quality() {
        // Every subsequence matches, but a tight one must beat a scattered one across a long name.
        let tight = name_similarity("artcl", "Article");
        let scattered = name_similarity("artcl", "AddReturnClient");
        assert!((6_000..7_000).contains(&tight));
        assert!((6_000..7_000).contains(&scattered));
        assert!(tight > scattered, "{tight} vs {scattered}");

        let context = name_similarity("Cntxt", "Context");
        let nested_context = name_similarity("Cntxt", "DataContextTests");
        assert!(context > nested_context, "{context} vs {nested_context}");
        assert!(name_similarity("psej", "PriceStockExportJob") > 6_000);
    }

    #[test]
    fn typo_matching_allows_two_edits_from_four_characters() {
        // "Artikel" is not a subsequence of "Article"; it is a substitution plus a transposition.
        let typo = name_similarity("Artikel", "Article");
        assert!((5_000..6_000).contains(&typo), "{typo}");
        assert_eq!(name_similarity("Cot", "Cat"), 0);
        assert_eq!(name_similarity("Artikel", "Warehouse"), 0);
    }

    #[test]
    fn two_character_terms_match_only_at_word_boundaries() {
        assert!((8_000..9_000).contains(&name_similarity("16", "Database_16")));
        assert!((8_000..9_000).contains(&name_similarity("16", "LaikaDatabase16")));
        assert!(name_similarity("16", "Database_16") > name_similarity("16", "LaikaDatabase16"));
        assert_eq!(name_similarity("16", "Database19"), 0);
        assert_eq!(name_similarity("as", "DatabaseContext"), 0);
        assert_eq!(name_similarity("se", "Database"), 0);
    }

    #[test]
    fn a_boundary_occurrence_outranks_an_earlier_ordinary_one() {
        // "cat" appears at index 1 and again at the "Catalog" boundary.
        assert!((8_000..9_000).contains(&name_similarity("cat", "ScatterCatalog")));
        assert!((7_000..8_000).contains(&name_similarity("cat", "Scatter")));
        assert!((8_000..9_000).contains(&name_similarity("Payment", "ProcessPaymentJob")));
    }

    #[test]
    fn typo_matching_is_bounded_by_query_length_and_distance() {
        assert_eq!(osa_distance("Cot", "Cat"), 1);
        assert_eq!(name_similarity("Cot", "Cat"), 0);

        assert_eq!(osa_distance("Artcle", "Article"), 1);
        assert!(name_similarity("Artcle", "Article") > 0);

        assert_eq!(osa_distance("abxdefyhij", "abcdefghij"), 2);
        assert!(name_similarity("abxdefyhij", "abcdefghij") > 0);

        assert_eq!(osa_distance("abxdefyhiz", "abcdefghij"), 3);
        assert_eq!(name_similarity("abxdefyhiz", "abcdefghij"), 0);

        assert_eq!(osa_distance("DatabaseContexts", "DatabaseContext"), 1);
        assert!(name_similarity("DatabaseContexts", "DatabaseContext") > 0);
    }

    #[test]
    fn matching_rejects_unrelated_and_short_coincidental_names() {
        assert_eq!(
            name_similarity("DefinitelyNoSuchSymbolQzx", "ArticleDto"),
            0
        );
        assert_eq!(name_similarity("id", "Build"), 0);
        assert_eq!(name_similarity("--", "DatabaseContext"), 0);
    }

    #[test]
    fn query_terms_make_quoted_whitespace_equivalent_and_ignore_punctuation() {
        assert_eq!(
            query_terms(&[
                "Acme Tools".to_owned(),
                "--".to_owned(),
                "Widget".to_owned()
            ])
            .unwrap(),
            ["Acme", "Tools", "Widget"]
        );
        assert!(query_terms(&["::".to_owned()]).is_err());
    }

    #[test]
    fn zero_limit_returns_no_results() {
        let index = search_fixture();
        assert!(
            collapsed_search(
                &index,
                &["Anything".to_owned()],
                SearchOptions {
                    ..SearchOptions::new(Path::new("/code"), 0)
                },
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn multi_term_ranking_is_order_independent_and_keeps_partial_matches() {
        let index = search_fixture();
        let forward = collapsed_search(
            &index,
            &["Acme".to_owned(), "Widget".to_owned()],
            SearchOptions {
                symbol_kind: Some("class"),
                ..SearchOptions::new(Path::new("/work"), 10)
            },
        )
        .unwrap();
        let reverse = collapsed_search(
            &index,
            &["Widget".to_owned(), "Acme".to_owned()],
            SearchOptions {
                symbol_kind: Some("class"),
                ..SearchOptions::new(Path::new("/work"), 10)
            },
        )
        .unwrap();

        let forward_names = forward
            .iter()
            .map(|result| result.representative.name.as_str())
            .collect::<Vec<_>>();
        let reverse_names = reverse
            .iter()
            .map(|result| result.representative.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(forward_names, reverse_names);
        assert_eq!(forward_names[0], "Widget");
        assert!(forward_names.contains(&"AcmeOnly"));
        assert_eq!(forward_names.last(), Some(&"AcmeOnly"));

        let short_exact = collapsed_search(
            &index,
            &["Widget".to_owned()],
            SearchOptions {
                symbol_kind: Some("class"),
                ..SearchOptions::new(Path::new("/work"), 10)
            },
        )
        .unwrap();
        assert_eq!(short_exact[0].representative.name, "Widget");
        assert_eq!(short_exact[1].representative.name, "Tools");
    }

    fn symbol(name: &str, qualified_name: &str, kind: &str) -> Symbol {
        Symbol {
            name: name.to_owned(),
            qualified_name: qualified_name.to_owned(),
            kind: kind.to_owned(),
            namespace: qualified_name
                .strip_suffix(name)
                .and_then(|scope| scope.strip_suffix('.'))
                .map(str::to_owned),
            parent: None,
            start_line: 1,
            start_column: 1,
            end_line: 1,
            end_column: 1,
        }
    }

    type Files = Vec<(StoredRepository, String, Vec<Symbol>)>;

    fn build(files: &Files) -> Index {
        build_from(files, None)
    }

    fn build_from(files: &Files, previous: Option<Index>) -> Index {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("index.sqlite");
        let mut repositories: Vec<StoredRepository> = Vec::new();
        let mut entries = Vec::new();
        for (number, (repository, path, symbols)) in files.iter().enumerate() {
            let known = repositories.iter().position(|other| other == repository);
            let position = known.unwrap_or(repositories.len());
            if known.is_none() {
                repositories.push(repository.clone());
            }
            entries.push(SourceEntry {
                repository: position as u32,
                number: number as u32,
                path,
                stamp: content_stamp(format!("{symbols:?}").as_bytes()),
            });
        }
        let stamps = entries.iter().map(|entry| entry.stamp).collect::<Vec<_>>();
        let builder = IndexBuilder::new(repositories, entries, previous);
        builder.missing().for_each(|file| {
            let (_, number) = builder.source(file);
            let (_, _, symbols) = &files[number as usize];
            builder
                .add_symbols(file, stamps[number as usize], symbols)
                .unwrap();
        });
        let index = builder.complete().unwrap();
        index.write(&path, &IndexMetadata::default()).unwrap();
        Index::open(&path).unwrap()
    }

    fn search_fixture() -> Index {
        let repository = StoredRepository {
            root: "/work/repo".to_owned(),
            revision: "abc123".to_owned(),
            ..StoredRepository::default()
        };
        build(
            &[
                ("Widget", "Acme.Tools.Widget"),
                ("Tools", "Acme.Widget.Tools"),
                ("AcmeOnly", "AcmeOnly"),
            ]
            .map(|(name, qualified_name)| {
                (
                    repository.clone(),
                    format!("src/{name}.cs"),
                    vec![symbol(name, qualified_name, "class")],
                )
            })
            .to_vec(),
        )
    }

    #[test]
    fn regex_filter_matches_nested_file_extensions() {
        let filter = Regex::new(r"\.cs$").unwrap();
        assert!(filter.is_match("algorithms/Deflate/GzipDecompress.cs"));
        assert!(!filter.is_match("src/search.rs"));
    }

    #[test]
    fn git_state_reports_fetch_age_and_off_default_branches() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let remote = Some("git@example.com:acme/shop.git");

        assert_eq!(
            git_state(
                remote,
                Some("main"),
                Some("main"),
                Some(now - 2 * 24 * 60 * 60)
            ),
            Some("fetch:2d".to_owned())
        );
        assert_eq!(
            git_state(
                remote,
                Some("main"),
                Some("feature/payments"),
                Some(now - 5 * 24 * 60 * 60)
            ),
            Some("fetch:5d  branch:feature/payments".to_owned())
        );
        assert_eq!(
            git_state(remote, None, Some("main"), None),
            Some("fetch:?  branch:?".to_owned())
        );
        // A repository without a remote has no origin to be measured against.
        assert_eq!(git_state(None, Some("main"), Some("main"), Some(now)), None);
    }

    #[test]
    fn match_tiers_name_the_score_bands() {
        assert_eq!(
            match_tier(name_similarity("DatabaseContext", "DatabaseContext") as u16),
            "exact"
        );
        assert_eq!(
            match_tier(name_similarity("Database", "DatabaseContext") as u16),
            "prefix"
        );
        assert_eq!(
            match_tier(name_similarity("Context", "DatabaseContext") as u16),
            "substring"
        );
        assert_eq!(
            match_tier(name_similarity("DbCtx", "DatabaseContext") as u16),
            "abbrev"
        );
        assert_eq!(
            match_tier(name_similarity("DatabsaeContext", "DatabaseContext") as u16),
            "typo"
        );
    }

    #[test]
    fn tiers_survive_the_qualified_discount_and_multi_term_averaging() {
        let index = search_fixture();

        // An exact qualified-name hit is scored 9900 for ranking; the tier must
        // still call it exact rather than demoting it a band.
        let qualified = collapsed_search(
            &index,
            &["Acme.Tools.Widget".to_owned()],
            SearchOptions {
                ..SearchOptions::new(Path::new("/work"), 10)
            },
        )
        .unwrap();
        assert_eq!(match_tier(qualified[0].representative.match_score), "exact");

        // One exact term averaged with a term nothing covers must not read as a typo.
        let partial = collapsed_search(
            &index,
            &["Widget".to_owned(), "Zzzqqqxyz".to_owned()],
            SearchOptions {
                ..SearchOptions::new(Path::new("/work"), 10)
            },
        )
        .unwrap();
        assert_eq!(partial[0].representative.name, "Widget");
        assert_eq!(match_tier(partial[0].representative.match_score), "exact");
    }
}
