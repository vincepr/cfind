//! Numbers distinct byte strings from many threads.

use std::sync::{PoisonError, RwLock};

use anyhow::{Context, Result};

use super::{arena::Arena, builder::hash};

const SHARDS: usize = 64;
/// Numbers are below this.
pub(super) const NUMBER_LIMIT: u32 = 1 << 31;

/// Gives equal strings the same number. They live in one arena per shard, which costs a few bytes
/// per string where a map would cost about sixty.
pub(super) struct Interner {
    shards: Vec<RwLock<Shard>>,
}

#[derive(Default)]
struct Shard {
    strings: Arena,
    /// Open addressing; position + 1, or 0 for a free slot. The length is a power of two.
    slots: Vec<u32>,
}

impl Shard {
    /// Position of the string, or the slot it belongs into.
    fn find(&self, string: &[u8], key: u64) -> std::result::Result<u32, usize> {
        let mask = self.slots.len().wrapping_sub(1);
        // The low bits choose the shard.
        let mut slot = (key >> 32) as usize & mask;
        loop {
            match self.slots.get(slot) {
                None | Some(0) => return Err(slot),
                Some(&entry) if self.strings.get(entry as usize - 1) == string => {
                    return Ok(entry - 1);
                }
                Some(_) => slot = (slot + 1) & mask,
            }
        }
    }

    fn insert(&mut self, string: &[u8], key: u64) -> Result<u32> {
        if (self.strings.len() + 1) * 4 > self.slots.len() * 3 {
            self.slots = vec![0; (self.slots.len() * 2).max(64)];
            for index in 0..self.strings.len() {
                let string = self.strings.get(index);
                if let Err(slot) = self.find(string, hash(string)) {
                    self.slots[slot] = index as u32 + 1;
                }
            }
        }
        let slot = match self.find(string, key) {
            Ok(index) => return Ok(index),
            Err(slot) => slot,
        };
        self.strings.push(string)?;
        self.slots[slot] = self.strings.len() as u32;
        Ok(self.strings.len() as u32 - 1)
    }
}

impl Interner {
    pub(super) fn new() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| RwLock::default()).collect(),
        }
    }

    pub(super) fn intern(&self, string: &[u8]) -> Result<u32> {
        let key = hash(string);
        let shard_number = key as usize % SHARDS;
        let shard = &self.shards[shard_number];
        let known = shard
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .find(string, key);
        let index = match known {
            Ok(index) => index,
            Err(_) => shard
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(string, key)?,
        };
        number(index as usize, shard_number)
    }

    pub(super) fn freeze(self) -> FrozenStrings {
        FrozenStrings(
            self.shards
                .into_iter()
                .map(|shard| {
                    let mut shard = shard.into_inner().unwrap_or_else(PoisonError::into_inner);
                    shard.slots = Vec::new();
                    shard
                })
                .collect(),
        )
    }
}

/// The strings of an interner by number.
pub(super) struct FrozenStrings(Vec<Shard>);

impl FrozenStrings {
    pub(super) fn len(&self) -> usize {
        self.0.iter().map(|shard| shard.strings.len()).sum()
    }

    /// All numbers are below this.
    pub(super) fn limit(&self) -> usize {
        self.0
            .iter()
            .map(|shard| shard.strings.len() * SHARDS)
            .max()
            .unwrap_or_default()
    }

    pub(super) fn get(&self, number: u32) -> &[u8] {
        self.0[number as usize % SHARDS]
            .strings
            .get(number as usize / SHARDS)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&[u8], u32)> {
        self.0.iter().enumerate().flat_map(|(shard_number, shard)| {
            (0..shard.strings.len()).map(move |index| {
                (
                    shard.strings.get(index),
                    (index * SHARDS + shard_number) as u32,
                )
            })
        })
    }
}

/// Position in a shard and the shard as one number.
fn number(index: usize, shard: usize) -> Result<u32> {
    u32::try_from(index * SHARDS + shard)
        .ok()
        .filter(|number| *number < NUMBER_LIMIT)
        .context("too many distinct entries for one index")
}
