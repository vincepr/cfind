//! Exact match scores. Names are compared as sequences of small codes: every character that occurs
//! in the query has its own code and all others share `OTHER`. Query characters are only ever
//! compared with candidate characters, so no score depends on what an `OTHER` stood for.

use std::collections::HashMap;

use anyhow::{Result, bail};

pub(super) const OTHER: u8 = 0;
/// ASCII bytes that separate words and are not part of the canonical name.
pub(super) const SEPARATOR: u8 = u8::MAX;
pub(super) const EXACT: u32 = 10_000;
pub(super) const PREFIX: u32 = 9_000;
pub(super) const BOUNDARY: u32 = 8_000;
pub(super) const SUBSTRING: u32 = 7_000;
const SUBSEQUENCE: u32 = 6_000;
const TYPO: u32 = 5_000;
/// Edits a typo match may contain.
pub(super) const TYPO_LIMIT: usize = 2;
pub(super) const TYPO_MINIMUM_LENGTH: usize = 4;
pub(super) const SUBSEQUENCE_MINIMUM_LENGTH: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Separator,
    Lower,
    Upper,
    Digit,
}

const CLASSES: [Class; 256] = {
    let mut classes = [Class::Separator; 256];
    let mut byte = 0;
    while byte < 128 {
        classes[byte] = match byte as u8 {
            b'a'..=b'z' => Class::Lower,
            b'A'..=b'Z' => Class::Upper,
            b'0'..=b'9' => Class::Digit,
            _ => Class::Separator,
        };
        byte += 1;
    }
    classes
};

/// Codes of the characters in the query.
pub(super) struct Alphabet {
    ascii: [u8; 256],
    other: HashMap<char, u8>,
}

impl Alphabet {
    /// Returns the alphabet of all terms and the canonical form of each.
    pub(super) fn new(terms: &[String]) -> Result<(Self, Vec<Vec<u8>>)> {
        let mut alphabet = Self {
            ascii: [SEPARATOR; 256],
            other: HashMap::new(),
        };
        for byte in 0..=127_u8 {
            if byte.is_ascii_alphanumeric() {
                alphabet.ascii[usize::from(byte)] = OTHER;
            }
        }
        let mut next = OTHER;
        for character in terms
            .iter()
            .flat_map(|term| term.chars())
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
        {
            if alphabet.code(character) != OTHER {
                continue;
            }
            next += 1;
            if next == SEPARATOR {
                bail!("search query has too many different characters");
            }
            if character.is_ascii_alphanumeric() {
                alphabet.ascii[character as usize] = next;
                alphabet.ascii[character.to_ascii_uppercase() as usize] = next;
            } else {
                alphabet.other.insert(character, next);
            }
        }
        let codes = terms
            .iter()
            .map(|term| {
                let mut canonical = Canonical::default();
                canonical.append(term.as_bytes(), &alphabet);
                canonical.codes
            })
            .collect();
        Ok((alphabet, codes))
    }

    /// Code of a lowercase character.
    fn code(&self, character: char) -> u8 {
        if character.is_ascii_alphanumeric() {
            self.ascii[character as usize]
        } else {
            self.other.get(&character).copied().unwrap_or(OTHER)
        }
    }

    /// Code of an ASCII byte, `SEPARATOR` if it only separates words.
    #[inline]
    pub(super) fn ascii(&self, byte: u8) -> u8 {
        self.ascii[usize::from(byte)]
    }
}

/// A name without separators and case, and where its words begin.
#[derive(Default)]
pub(super) struct Canonical {
    pub codes: Vec<u8>,
    boundaries: Vec<bool>,
}

impl Canonical {
    pub(super) fn clear(&mut self) {
        self.codes.clear();
        self.boundaries.clear();
    }

    /// Adds text that is separated from what came before.
    pub(super) fn append(&mut self, text: &[u8], alphabet: &Alphabet) {
        if text.is_ascii() {
            self.append_ascii(text, alphabet);
        } else {
            self.append_text(&String::from_utf8_lossy(text), alphabet);
        }
    }

    fn append_ascii(&mut self, text: &[u8], alphabet: &Alphabet) {
        let start = self.codes.len();
        self.codes.resize(start + text.len(), OTHER);
        self.boundaries.resize(start + text.len(), false);
        let (codes, boundaries) = (&mut self.codes[start..], &mut self.boundaries[start..]);
        let mut length = 0;
        let mut previous = Class::Separator;
        for &byte in text {
            let class = CLASSES[usize::from(byte)];
            // Overwritten by the next byte if this one is a separator.
            codes[length] = alphabet.ascii[usize::from(byte)];
            boundaries[length] = match previous {
                Class::Separator => true,
                Class::Lower => class != Class::Lower,
                Class::Upper => class == Class::Digit,
                Class::Digit => class != Class::Digit,
            };
            length += usize::from(class != Class::Separator);
            previous = class;
        }
        self.codes.truncate(start + length);
        self.boundaries.truncate(start + length);
    }

    fn append_text(&mut self, text: &str, alphabet: &Alphabet) {
        let mut previous: Option<char> = None;
        for character in text.chars() {
            if !character.is_alphanumeric() {
                previous = None;
                continue;
            }
            let mut boundary = previous.is_none_or(|previous| {
                (previous.is_lowercase() && character.is_uppercase())
                    || previous.is_alphabetic() != character.is_alphabetic()
            });
            for lowercase in character.to_lowercase() {
                self.codes.push(alphabet.code(lowercase));
                // One character can become several; only the first begins the word.
                self.boundaries.push(std::mem::take(&mut boundary));
            }
            previous = Some(character);
        }
    }
}

/// Reusable memory for scoring.
#[derive(Default)]
pub(super) struct Scratch {
    carried: Vec<i32>,
}

/// Score from 0 to 10,000 of one query term against one name. The bands are explained in the
/// README and named by `match_tier`.
pub(super) fn similarity(query: &[u8], candidate: &Canonical, scratch: &mut Scratch) -> u32 {
    let codes = candidate.codes.as_slice();
    if query.is_empty() || codes.is_empty() {
        return 0;
    }
    // Every band but the last is a special case of a subsequence match.
    if is_subsequence(query, codes) {
        contained_similarity(query, candidate, scratch)
    } else {
        typo_similarity(query, codes)
    }
}

/// `similarity` for a query that is known to be a subsequence of the candidate.
pub(super) fn contained_similarity(
    query: &[u8],
    candidate: &Canonical,
    scratch: &mut Scratch,
) -> u32 {
    let codes = candidate.codes.as_slice();
    if codes.len() == query.len() {
        return EXACT;
    }
    if codes.starts_with(query) {
        return PREFIX + closeness(query.len(), codes.len(), 900);
    }
    // Two-character terms match only at a word boundary; shorter ones would match nearly
    // anything.
    let mut inside = false;
    if query.len() >= 2 {
        for position in 1..=codes.len() - query.len() {
            if codes[position] == query[0] && codes[position..].starts_with(query) {
                if candidate.boundaries[position] {
                    return BOUNDARY + closeness(query.len(), codes.len(), 900);
                }
                inside = true;
            }
        }
    }
    if query.len() >= SUBSEQUENCE_MINIMUM_LENGTH {
        if inside {
            return SUBSTRING + closeness(query.len(), codes.len(), 900);
        }
        // Alignment alone saturates on names with many word boundaries, so average it with
        // how much of the candidate the query covers: a tight match in a short name wins.
        return subsequence_score(
            subsequence_quality(query, candidate, scratch),
            query.len(),
            codes.len(),
        );
    }
    0
}

fn typo_similarity(query: &[u8], codes: &[u8]) -> u32 {
    // A typo match keeps the query intact except for up to two edits, so it stays below any
    // subsequence match; the score grows with how much of a long name the edits leave untouched.
    if query.len() < TYPO_MINIMUM_LENGTH || query.len().abs_diff(codes.len()) > TYPO_LIMIT {
        return 0;
    }
    match edit_distance(query, codes) {
        Some(distance) if distance > 0 => {
            let longest = query.len().max(codes.len()) as u32;
            TYPO + (999 * (longest - distance)) / longest
        }
        _ => 0,
    }
}

fn subsequence_score(alignment: u32, query_length: usize, candidate_length: usize) -> u32 {
    SUBSEQUENCE + (alignment + closeness(query_length, candidate_length, 999)) / 2
}

/// The best score an ordered subsequence can reach at these lengths.
pub(super) fn subsequence_bound(query_length: usize, candidate_length: usize) -> u32 {
    subsequence_score(999, query_length, candidate_length)
}

pub(super) fn closeness(query_length: usize, candidate_length: usize, range: u32) -> u32 {
    (query_length.min(candidate_length) as u32 * range) / candidate_length.max(1) as u32
}

fn is_subsequence(query: &[u8], candidate: &[u8]) -> bool {
    let mut remaining = query.iter();
    let mut wanted = remaining.next();
    for code in candidate {
        if wanted == Some(code) {
            wanted = remaining.next();
        }
    }
    wanted.is_none()
}

/// Alignment quality from 1 to 999 for a subsequence match: word-boundary hits earn a bonus and
/// gaps cost, so a tight, well-aligned match such as `artcl` in `Article` outranks a scattered one.
fn subsequence_quality(query: &[u8], candidate: &Canonical, scratch: &mut Scratch) -> u32 {
    const MATCH: i32 = 16;
    const GAP: i32 = 4;
    const START_BONUS: i32 = 22;
    const BOUNDARY_BONUS: i32 = 10;
    const UNMATCHED: i32 = i32::MIN / 4;
    const MAX_TAIL_PENALTY: usize = 12;

    let codes = candidate.codes.as_slice();
    // carried[i] is the score of the best alignment of query[..=i] so far, gap-adjusted so that
    // distant predecessors cost more.
    let carried = &mut scratch.carried;
    carried.clear();
    carried.resize(query.len(), UNMATCHED);
    let mut score = UNMATCHED;
    let mut end = None;
    for (position, code) in codes.iter().enumerate() {
        if *code == OTHER {
            continue;
        }
        let distance = GAP * position as i32;
        // Backwards, so that no alignment uses this position twice.
        for index in (0..query.len()).rev() {
            if query[index] != *code {
                continue;
            }
            let before = match index {
                0 => 0,
                _ if carried[index - 1] == UNMATCHED => continue,
                _ => carried[index - 1] - distance + GAP,
            };
            let aligned = before
                + match position {
                    0 => MATCH + START_BONUS,
                    _ if candidate.boundaries[position] => MATCH + BOUNDARY_BONUS,
                    _ => MATCH,
                };
            if index + 1 == query.len() && aligned > score {
                score = aligned;
                end = Some(position);
            }
            carried[index] = carried[index].max(aligned + distance);
        }
    }
    let Some(end) = end else { return 1 };
    let tail = (codes.len() - 1 - end).min(MAX_TAIL_PENALTY) as i32;
    let ideal = MATCH * query.len() as i32 + START_BONUS;
    (999 * (score - tail).max(1) / ideal).clamp(1, 999) as u32
}

/// Optimal string alignment distance, or `None` above `TYPO_LIMIT`. Only cells within the limit of
/// the diagonal can matter, so the cost is linear.
fn edit_distance(query: &[u8], candidate: &[u8]) -> Option<u32> {
    const BAND: usize = 2 * TYPO_LIMIT + 1;
    const FAR: u32 = u32::MAX / 2;
    if query.len().abs_diff(candidate.len()) > TYPO_LIMIT {
        return None;
    }
    // Cell k of row i is the distance between the first i query codes and the first
    // i + k - TYPO_LIMIT candidate codes.
    let mut before = [FAR; BAND];
    let mut previous: [u32; BAND] =
        std::array::from_fn(|k| k.checked_sub(TYPO_LIMIT).map_or(FAR, |j| j as u32));
    for i in 1..=query.len() {
        let mut row = [FAR; BAND];
        for k in 0..BAND {
            let Some(j) = (i + k)
                .checked_sub(TYPO_LIMIT)
                .filter(|j| *j <= candidate.len())
            else {
                continue;
            };
            let mut distance = if k + 1 < BAND {
                previous[k + 1] + 1
            } else {
                FAR
            };
            if k > 0 {
                distance = distance.min(row[k - 1] + 1);
            }
            if j > 0 {
                let differs = query[i - 1] != candidate[j - 1];
                distance = distance.min(previous[k] + u32::from(differs));
                if i > 1
                    && j > 1
                    && query[i - 1] == candidate[j - 2]
                    && query[i - 2] == candidate[j - 1]
                {
                    distance = distance.min(before[k] + 1);
                }
            }
            row[k] = distance;
        }
        if row.iter().min() > Some(&(TYPO_LIMIT as u32)) && previous.iter().min() > Some(&1) {
            return None;
        }
        before = previous;
        previous = row;
    }
    let distance = previous[candidate.len() + TYPO_LIMIT - query.len()];
    (distance <= TYPO_LIMIT as u32).then_some(distance)
}
