//! Many small byte strings in few pieces of memory.

use anyhow::{Context, Result};

use super::format::{Cursor, put_varint};

const BLOCK_BITS: u32 = 16;
const BLOCK: usize = 1 << BLOCK_BITS;

/// A list of byte strings. They are written into blocks that never move: one growing buffer would
/// leave holes in the heap that are of no use to anyone, which adds up over many arenas.
#[derive(Default)]
pub(super) struct Arena {
    blocks: Vec<Vec<u8>>,
    /// Block and offset of every string, which begins with its length.
    starts: Vec<u32>,
}

impl Arena {
    pub(super) fn len(&self) -> usize {
        self.starts.len()
    }

    pub(super) fn get(&self, index: usize) -> &[u8] {
        let start = self.starts[index] as usize;
        let mut input = Cursor::new(&self.blocks[start >> BLOCK_BITS][start % BLOCK..]);
        // Written by `push`.
        input.block().unwrap_or_default()
    }

    pub(super) fn push(&mut self, string: &[u8]) -> Result<()> {
        let needed = string.len() + 5;
        let has_room = |block: &Vec<u8>| block.len() + needed <= BLOCK;
        if !self.blocks.last().is_some_and(has_room) {
            // Longer strings get a block of their own.
            self.blocks.push(Vec::with_capacity(needed.max(BLOCK)));
        }
        let block = self.blocks.len() - 1;
        let bytes = &mut self.blocks[block];
        let start = u32::try_from(block << BLOCK_BITS | bytes.len())
            .ok()
            .context("the symbols exceed the limits of an index")?;
        put_varint(bytes, string.len() as u64);
        bytes.extend_from_slice(string);
        self.starts.push(start);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_of_all_lengths_are_kept() {
        let mut arena = Arena::default();
        let lengths = [0, 1, 200, BLOCK - 6, BLOCK - 5, 3, BLOCK, 3 * BLOCK, 0, 7];
        for (index, length) in lengths.into_iter().enumerate() {
            arena.push(&vec![index as u8; length]).unwrap();
        }
        assert_eq!(arena.len(), lengths.len());
        for (index, length) in lengths.into_iter().enumerate() {
            assert!(arena.get(index) == vec![index as u8; length]);
        }
    }
}
