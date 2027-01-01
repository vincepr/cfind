//! Writes index files from chunks that are new or copied from another index.

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
};

use anyhow::{Context, Result};

use super::{
    format::{ChunkInfo, FORMAT_VERSION, Header, MAGIC, compress},
    reader::Index,
};

/// Measured on 5.6 million symbols: level 3 is 4% larger, and level 15 is 5% smaller but
/// compresses five times slower. Reading is equally fast.
const COMPRESSION_LEVEL: i32 = 6;

pub(super) enum Chunk {
    New {
        compressed: Vec<u8>,
        raw: usize,
    },
    /// Copied from the index given to `write` without looking inside.
    Kept(ChunkInfo),
}

impl Chunk {
    pub(super) fn new(raw: Vec<u8>) -> Result<Self> {
        Ok(Self::New {
            compressed: compress(&raw, COMPRESSION_LEVEL)?,
            raw: raw.len(),
        })
    }
}

/// Chunks in the order of `Section::ALL`.
pub(super) type Sections = [Vec<Chunk>; 6];

/// Writes preamble, header, and chunks. Chunk offsets follow from their order.
pub(super) fn write(
    path: &Path,
    mut header: Header,
    sections: Sections,
    source: Option<&Index>,
) -> Result<()> {
    for (infos, chunks) in header.sections.iter_mut().zip(&sections) {
        *infos = chunks
            .iter()
            .map(|chunk| match chunk {
                Chunk::New { compressed, raw } => ChunkInfo {
                    offset: 0,
                    compressed: compressed.len(),
                    raw: *raw,
                },
                Chunk::Kept(info) => *info,
            })
            .collect();
    }
    let compressed = compress(&header.encode(), COMPRESSION_LEVEL)?;
    let length = u32::try_from(compressed.len()).context("the index header is too large")?;
    let result = || -> io::Result<()> {
        let mut file = File::create(path)?;
        let mut output = BufWriter::with_capacity(1 << 18, &mut file);
        output.write_all(&MAGIC)?;
        output.write_all(&FORMAT_VERSION.to_le_bytes())?;
        output.write_all(&length.to_le_bytes())?;
        output.write_all(&compressed)?;
        let mut buffer = Vec::new();
        for chunk in sections.into_iter().flatten() {
            match (chunk, source) {
                (Chunk::New { compressed, .. }, _) => output.write_all(&compressed)?,
                (Chunk::Kept(info), Some(source)) => {
                    buffer.resize(info.compressed, 0);
                    source.read_compressed(info, &mut buffer)?;
                    output.write_all(&buffer)?;
                }
                (Chunk::Kept(_), None) => return Err(io::ErrorKind::InvalidInput.into()),
            }
        }
        output.flush()?;
        drop(output);
        // Renaming an index that is not on disk yet could leave a damaged one after a crash.
        file.sync_all()
    };
    result().with_context(|| format!("could not write index to {}", path.display()))
}

/// Writes `source` again with another header, which must describe the same files and symbols.
pub(super) fn write_copy(path: &Path, header: Header, source: &Index) -> Result<()> {
    let sections = header
        .sections
        .each_ref()
        .map(|chunks| chunks.iter().copied().map(Chunk::Kept).collect());
    write(path, header, sections, Some(source))
}
