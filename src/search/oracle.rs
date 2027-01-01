//! The search of cfind 0.3.1, kept as the reference the engine is tested against. It scores every
//! symbol from its text, sorts all matches, and collapses afterwards. Do not optimize it.

use std::{cmp::Ordering, collections::HashMap, path::Path};

use regex::Regex;
use strsim::osa_distance;

use super::{Collapse, SearchOptions, kind_rank, query_terms};
use crate::{
    CollapsedResult, SearchResult, Symbol,
    git::{remote_branch_file_url, remote_file_url},
    index::StoredRepository,
};

struct RankedResult {
    result: SearchResult,
    repository_root: String,
    full_coverage: bool,
    covered_terms: usize,
    exact_short_terms: usize,
    similarity: u32,
    is_test: bool,
    proximity: (usize, usize),
}

/// `files` must be in index order, which decides between equal symbols of one line.
pub(super) fn search(
    files: &[(StoredRepository, String, Vec<Symbol>)],
    query_parts: &[String],
    options: SearchOptions<'_>,
) -> Vec<CollapsedResult> {
    let terms = query_terms(query_parts).unwrap();
    let ranked = rank(files, &terms, options);
    // A namespace has no declaring type, so it is keyed apart from a type of the
    // same qualified name rather than merged with it.
    type GroupKey = (String, bool, String);
    let mut namespaces: HashMap<(String, String), usize> = HashMap::new();
    let mut groups: HashMap<GroupKey, usize> = HashMap::new();
    let mut results: Vec<CollapsedResult> = Vec::new();
    for mut item in ranked {
        // One namespace declared across many files is one concept, not many hits.
        let namespace_key = (item.result.kind == "namespace").then(|| {
            (
                item.repository_root.clone(),
                item.result.name.to_ascii_lowercase(),
            )
        });
        if let Some(key) = &namespace_key
            && let Some(index) = namespaces.get(key).copied()
        {
            *results[index].match_count.as_mut().unwrap() += 1;
            continue;
        }
        let index = match collapse_key(&item, options.collapse) {
            None => {
                results.push(CollapsedResult {
                    representative: item.result,
                    match_count: Some(1),
                });
                results.len() - 1
            }
            // Counting past --limit keeps one row per group and a complete count.
            Some(key) => match groups.get(&key).copied() {
                Some(index) => {
                    let group = &mut results[index];
                    *group.match_count.as_mut().unwrap() += 1;
                    // A group reads better named by its own type than by one of
                    // its members, whenever that type matched the query too.
                    if item.result.qualified_name == key.2
                        && group.representative.qualified_name != key.2
                    {
                        item.result.match_score = item
                            .result
                            .match_score
                            .max(group.representative.match_score);
                        group.representative = item.result;
                    }
                    index
                }
                None => {
                    groups.insert(key, results.len());
                    results.push(CollapsedResult {
                        representative: item.result,
                        match_count: Some(1),
                    });
                    results.len() - 1
                }
            },
        };
        if let Some(key) = namespace_key {
            namespaces.insert(key, index);
        }
    }
    results.truncate(options.limit);
    if options.collapse != Collapse::Type {
        for result in &mut results {
            result.match_count = None;
        }
    }
    results
}

fn collapse_key(item: &RankedResult, collapse: Collapse) -> Option<(String, bool, String)> {
    match collapse {
        Collapse::None => None,
        Collapse::Repository => Some((item.repository_root.clone(), false, String::new())),
        Collapse::Type => Some((
            item.repository_root.clone(),
            item.result.kind == "namespace",
            enclosing_qualified_name(&item.result)
                .unwrap_or(&item.result.qualified_name)
                .to_owned(),
        )),
    }
}

fn enclosing_qualified_name(result: &SearchResult) -> Option<&str> {
    result.parent.as_ref()?;
    let enclosing = result.qualified_name.strip_suffix(&result.name)?;
    enclosing
        .strip_suffix("::")
        .or_else(|| enclosing.strip_suffix('.'))
}

fn rank(
    files: &[(StoredRepository, String, Vec<Symbol>)],
    terms: &[String],
    options: SearchOptions<'_>,
) -> Vec<RankedResult> {
    let canonical_terms = terms
        .iter()
        .map(|term| canonical_name(term))
        .collect::<Vec<_>>();
    let path_filter = options
        .path_filter
        .map(|filter| Regex::new(filter).unwrap());
    let mut ranked = Vec::new();
    for (repository, relative_path, symbol) in
        files.iter().flat_map(|(repository, path, symbols)| {
            symbols
                .iter()
                .map(move |symbol| (repository, path.clone(), symbol.clone()))
        })
    {
        let Symbol {
            name,
            qualified_name,
            kind,
            parent,
            namespace,
            start_line,
            end_line,
            ..
        } = symbol;
        let StoredRepository {
            root,
            remote,
            revision,
            branch,
            ..
        } = repository.clone();
        if options.symbol_kind.is_some_and(|filter| kind != filter) {
            continue;
        }
        if path_filter
            .as_ref()
            .is_some_and(|filter| !filter.is_match(&relative_path))
        {
            continue;
        }
        let mut covered_terms = 0;
        let mut exact_short_terms = 0;
        let short_name = canonical_name(&name);
        let qualified = canonical_name(&qualified_name);
        let mut total_similarity = 0_u64;
        let mut best_term_score = 0_u32;
        for term in &canonical_terms {
            let short_score = canonical_similarity(term, &short_name);
            if short_score == 10_000 {
                exact_short_terms += 1;
            }
            let raw_qualified_score = if qualified_name == name {
                0
            } else {
                canonical_similarity(term, &qualified)
            };
            let qualified_score = match raw_qualified_score {
                0 => 0,
                10_000 => 9_900,
                score => score * 95 / 100,
            };
            let term_score = short_score.max(qualified_score);
            // The reported tier describes the best single term, before the
            // qualified-name discount and the multi-term average that ranking
            // uses - averaging an exact hit with a miss names no real band.
            best_term_score = best_term_score.max(short_score.max(raw_qualified_score));
            if term_score > 0 {
                covered_terms += 1;
                total_similarity += u64::from(term_score);
            }
        }
        if covered_terms == 0 {
            continue;
        }
        let similarity = (total_similarity / terms.len() as u64) as u32;
        let local_path = Path::new(&root).join(&relative_path);
        ranked.push(RankedResult {
            proximity: proximity(options.from, &local_path),
            result: SearchResult {
                name,
                qualified_name,
                kind,
                match_score: best_term_score.min(10_000) as u16,
                namespace,
                parent,
                local_path,
                relative_path: relative_path.clone(),
                start_line,
                end_line,
                remote_url: branch.as_deref().and_then(|branch| {
                    remote_branch_file_url(remote.as_deref(), branch, &relative_path, start_line)
                }),
                commit_url: remote_file_url(
                    remote.as_deref(),
                    &revision,
                    &relative_path,
                    start_line,
                    end_line,
                ),
                git_state: None,
            },
            repository_root: root,
            full_coverage: covered_terms == terms.len(),
            covered_terms,
            exact_short_terms,
            similarity,
            is_test: is_test_path(&relative_path),
        });
    }
    ranked.sort_by(compare_ranked);
    ranked
}

pub(super) fn name_similarity(query: &str, candidate: &str) -> u32 {
    canonical_similarity(&canonical_name(query), &canonical_name(candidate))
}

fn compare_ranked(left: &RankedResult, right: &RankedResult) -> Ordering {
    right
        .full_coverage
        .cmp(&left.full_coverage)
        .then_with(|| right.covered_terms.cmp(&left.covered_terms))
        .then_with(|| right.exact_short_terms.cmp(&left.exact_short_terms))
        .then_with(|| right.similarity.cmp(&left.similarity))
        .then_with(|| kind_rank(&left.result.kind).cmp(&kind_rank(&right.result.kind)))
        .then_with(|| left.is_test.cmp(&right.is_test))
        .then_with(|| right.proximity.0.cmp(&left.proximity.0))
        .then_with(|| left.proximity.1.cmp(&right.proximity.1))
        .then_with(|| left.result.local_path.cmp(&right.result.local_path))
        .then_with(|| left.result.start_line.cmp(&right.result.start_line))
}

/// Production code wins ties against its tests. Matches a `test`/`tests` directory or a file stem
/// ending in `test`, `tests`, or `spec`, which covers the C#, Rust, and TypeScript conventions.
fn is_test_path(relative_path: &str) -> bool {
    let (directories, file) = relative_path
        .rsplit_once('/')
        .unwrap_or(("", relative_path));
    let stem = file
        .rsplit_once('.')
        .map_or(file, |(stem, _)| stem)
        .to_ascii_lowercase();
    stem.ends_with("test")
        || stem.ends_with("tests")
        || stem.ends_with("spec")
        || directories.split('/').any(|directory| {
            directory.eq_ignore_ascii_case("test") || directory.eq_ignore_ascii_case("tests")
        })
}

fn canonical_similarity(query: &CanonicalName, candidate: &CanonicalName) -> u32 {
    if query.text.is_empty() || candidate.text.is_empty() {
        return 0;
    }
    if query.text == candidate.text {
        return 10_000;
    }

    let query_chars = &query.characters;
    let candidate_chars = &candidate.characters;
    if candidate_chars.starts_with(query_chars) {
        return 9_000 + length_closeness(query_chars.len(), candidate_chars.len(), 900);
    }
    // Two-character terms only match at a word boundary; shorter ones would match nearly anything.
    if query_chars.len() >= 2
        && candidate
            .boundaries
            .iter()
            .any(|&position| candidate_chars[position..].starts_with(query_chars.as_slice()))
    {
        return 8_000 + length_closeness(query_chars.len(), candidate_chars.len(), 900);
    }
    if query_chars.len() >= 3 && find_subslice(candidate_chars, query_chars).is_some() {
        return 7_000 + length_closeness(query_chars.len(), candidate_chars.len(), 900);
    }
    if query_chars.len() >= 3 && is_subsequence(query_chars, candidate_chars) {
        // Alignment alone saturates on names with many word boundaries, so average it with how
        // much of the candidate the query covers: a tight match in a short name wins.
        let alignment = subsequence_quality(query_chars, candidate_chars, &candidate.boundaries);
        let coverage = length_closeness(query_chars.len(), candidate_chars.len(), 999);
        return 6_000 + (alignment + coverage) / 2;
    }

    // A typo match keeps the query intact except for up to two edits, so it stays below any
    // subsequence match; the score grows with how much of a long name the edits leave untouched.
    const TYPO_LIMIT: usize = 2;
    if query_chars.len() < 4 || query_chars.len().abs_diff(candidate_chars.len()) > TYPO_LIMIT {
        return 0;
    }
    let distance = osa_distance(&query.text, &candidate.text);
    if distance == 0 || distance > TYPO_LIMIT {
        return 0;
    }
    let longest = query_chars.len().max(candidate_chars.len()) as u32;
    5_000 + (999 * (longest - distance as u32)) / longest
}

struct CanonicalName {
    text: String,
    characters: Vec<char>,
    boundaries: Vec<usize>,
}

fn canonical_name(value: &str) -> CanonicalName {
    let mut text = String::new();
    let mut boundaries = Vec::new();
    let mut previous: Option<char> = None;
    let mut position = 0;
    for character in value.chars() {
        if !character.is_alphanumeric() {
            previous = None;
            continue;
        }
        if previous.is_none()
            || previous.is_some_and(|previous| {
                (previous.is_lowercase() && character.is_uppercase())
                    || (previous.is_alphabetic() != character.is_alphabetic())
            })
        {
            boundaries.push(position);
        }
        for lowercase in character.to_lowercase() {
            text.push(lowercase);
            position += 1;
        }
        previous = Some(character);
    }
    let characters = text.chars().collect();
    CanonicalName {
        text,
        characters,
        boundaries,
    }
}

fn length_closeness(query_length: usize, candidate_length: usize, range: u32) -> u32 {
    (query_length.min(candidate_length) as u32 * range) / candidate_length.max(1) as u32
}

fn find_subslice(candidate: &[char], query: &[char]) -> Option<usize> {
    candidate
        .windows(query.len())
        .position(|window| window == query)
}

/// Cheap allocation-free guard so only real subsequence matches pay for the alignment scoring.
fn is_subsequence(query: &[char], candidate: &[char]) -> bool {
    let mut remaining = query.iter();
    let mut wanted = remaining.next();
    for character in candidate {
        if wanted == Some(character) {
            wanted = remaining.next();
        }
    }
    wanted.is_none()
}

/// Alignment quality from 1 to 999 for a subsequence match: word-boundary hits earn a bonus and
/// gaps cost, so a tight, well-aligned match such as `artcl` in `Article` outranks a scattered one.
fn subsequence_quality(query: &[char], candidate: &[char], boundaries: &[usize]) -> u32 {
    const MATCH: i32 = 16;
    const GAP: i32 = 4;
    const START_BONUS: i32 = 22;
    const BOUNDARY_BONUS: i32 = 10;
    const UNMATCHED: i32 = i32::MIN / 4;
    const MAX_TAIL_PENALTY: usize = 12;

    let bonus = |position: usize| match position {
        0 => START_BONUS,
        _ if boundaries.binary_search(&position).is_ok() => BOUNDARY_BONUS,
        _ => 0,
    };
    // best[i] is the score of the best alignment ending with the current query character at i.
    let mut best = candidate
        .iter()
        .enumerate()
        .map(|(position, character)| {
            if character == &query[0] {
                MATCH + bonus(position)
            } else {
                UNMATCHED
            }
        })
        .collect::<Vec<_>>();
    let mut next = vec![UNMATCHED; candidate.len()];
    for query_character in &query[1..] {
        next.fill(UNMATCHED);
        // Carries the best earlier alignment, gap-adjusted so distant predecessors cost more.
        let mut carried = UNMATCHED;
        for position in 0..candidate.len() {
            if position > 0 && best[position - 1] > UNMATCHED {
                carried = carried.max(best[position - 1] + GAP * (position as i32 - 1));
            }
            if &candidate[position] == query_character && carried > UNMATCHED {
                next[position] = MATCH + bonus(position) + carried - GAP * (position as i32 - 1);
            }
        }
        std::mem::swap(&mut best, &mut next);
    }
    let mut score = UNMATCHED;
    let mut end = None;
    for (position, &candidate_score) in best.iter().enumerate() {
        if candidate_score > score {
            score = candidate_score;
            end = Some(position);
        }
    }
    let Some(end) = end else { return 1 };
    let tail = (candidate.len() - 1 - end).min(MAX_TAIL_PENALTY) as i32;
    let ideal = MATCH * query.len() as i32 + START_BONUS;
    (999 * (score - tail).max(1) / ideal).clamp(1, 999) as u32
}

/// Vicinity of a result to the search origin, best first: how many leading path components the two
/// share, then - only for results inside the origin's own subtree - how far below it they sit.
/// Results outside that subtree compare equal, so an unrelated repository is never preferred just
/// for sitting at a shallower path than another.
fn proximity(from: &Path, target: &Path) -> (usize, usize) {
    let from = if from.is_file() {
        from.parent().unwrap_or(from)
    } else {
        from
    };
    let target = target.parent().unwrap_or(target);
    let from_components = from.components().collect::<Vec<_>>();
    let target_components = target.components().collect::<Vec<_>>();
    let shared = from_components
        .iter()
        .zip(&target_components)
        .take_while(|(left, right)| left == right)
        .count();
    let depth_below = if shared == from_components.len() {
        target_components.len() - shared
    } else {
        0
    };
    (shared, depth_below)
}
