//! Puts the names of an index in order.

use std::cmp::Ordering;

use anyhow::Result;
use rayon::prelude::*;

use super::interner::{FrozenStrings, NUMBER_LIMIT};

/// A name by its number and what usually decides the order, so that sorting rarely has to look at
/// the text. Kept small: there is one for every name of the index.
#[derive(Clone, Copy)]
struct SortKey {
    /// The first eight bytes, big-endian.
    start: [u32; 2],
    number: u32,
}

/// Names by sorted position: first those that `is_first` accepts, then all others.
pub(super) struct SortedNames<'a> {
    names: &'a FrozenStrings,
    keys: Vec<SortKey>,
    /// How many were accepted.
    pub first: usize,
}

/// Marks the names of the second group in `SortKey::number`.
const SECOND: u32 = NUMBER_LIMIT;

impl<'a> SortedNames<'a> {
    pub(super) fn new(names: &'a FrozenStrings, is_first: impl Fn(u32) -> bool) -> Self {
        let mut keys = Vec::with_capacity(names.len());
        let mut first = 0;
        for (name, number) in names.iter() {
            let mut start = [0; 8];
            let length = name.len().min(8);
            start[..length].copy_from_slice(&name[..length]);
            let start = u64::from_be_bytes(start);
            let group = if is_first(number) { 0 } else { SECOND };
            first += usize::from(group == 0);
            keys.push(SortKey {
                start: [(start >> 32) as u32, start as u32],
                number: number | group,
            });
        }
        keys.par_sort_unstable_by(|left, right| {
            (left.number & SECOND, left.start)
                .cmp(&(right.number & SECOND, right.start))
                .then_with(|| match left.number == right.number {
                    true => Ordering::Equal,
                    false => names
                        .get(left.number & !SECOND)
                        .cmp(names.get(right.number & !SECOND)),
                })
        });
        Self { names, keys, first }
    }

    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Calls `encode` with the names of every chunk, in parallel.
    pub(super) fn chunks<T: Send>(
        &self,
        size: usize,
        encode: impl Fn(Vec<&[u8]>) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        self.keys
            .par_chunks(size)
            .map(|keys| {
                encode(
                    keys.iter()
                        .map(|key| self.names.get(key.number & !SECOND))
                        .collect(),
                )
            })
            .collect()
    }

    /// Sorted position by number.
    pub(super) fn positions(&self) -> Vec<u32> {
        let mut positions = vec![0; self.names.limit()];
        for (position, key) in self.keys.iter().enumerate() {
            positions[(key.number & !SECOND) as usize] = position as u32;
        }
        positions
    }
}
