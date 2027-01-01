//! Reads `.git/index` directly. Everything this reader does not fully
//! understand is `None`, which sends the caller to `git ls-files`.

const HEADER_LENGTH: usize = 12;
/// Ten 32-bit stat fields precede the object id.
const STAT_LENGTH: usize = 40;

const FLAG_EXTENDED: u16 = 0x4000;
const FLAG_NAME_LENGTH: u16 = 0x0fff;
const EXTENDED_SKIP_WORKTREE: u16 = 0x4000;
const EXTENDED_INTENT_TO_ADD: u16 = 0x2000;

const TYPE_MASK: u32 = 0o170_000;
const TYPE_REGULAR: u32 = 0o100_000;
const TYPE_DIRECTORY: u32 = 0o040_000;
const TYPE_GITLINK: u32 = 0o160_000;

const EMPTY_BLOB_SHA1: [u8; 20] = [
    0xe6, 0x9d, 0xe2, 0x9b, 0xb2, 0xd1, 0xd6, 0x43, 0x4b, 0x8b, 0x29, 0xae, 0x77, 0x5a, 0xd8, 0xc2,
    0xe4, 0x8c, 0x53, 0x91,
];
const EMPTY_BLOB_SHA256: [u8; 32] = [
    0x47, 0x3a, 0x0f, 0x4c, 0x3b, 0xe8, 0xa9, 0x36, 0x81, 0xa2, 0x67, 0xe3, 0xb1, 0xe9, 0xa7, 0xdc,
    0xda, 0x11, 0x85, 0x43, 0x6f, 0xe1, 0x41, 0xf7, 0x74, 0x91, 0x20, 0xa3, 0x03, 0x72, 0x18, 0x13,
];

/// One index entry, borrowed from the reader only while it is visited.
pub(crate) struct Entry<'a> {
    pub path: &'a [u8],
    /// SHA-1 or SHA-256, as raw bytes.
    pub object_id: &'a [u8],
    pub stat: EntryStat,
    pub mode: u32,
    pub stage: u8,
    pub intent_to_add: bool,
}

impl Entry<'_> {
    pub fn is_regular_file(&self) -> bool {
        self.mode & TYPE_MASK == TYPE_REGULAR
    }

    pub fn is_gitlink(&self) -> bool {
        self.mode & TYPE_MASK == TYPE_GITLINK
    }

    pub fn is_empty_blob(&self) -> bool {
        self.object_id == EMPTY_BLOB_SHA1 || self.object_id == EMPTY_BLOB_SHA256
    }

    /// A sparse index folds a whole directory outside the checkout into one entry.
    pub fn is_sparse_directory(&self) -> bool {
        self.mode & TYPE_MASK == TYPE_DIRECTORY
    }
}

/// What Git remembers about the file it last compared with the object id.
/// Only Unix has a change time and inode to compare.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Clone, Copy)]
pub(crate) struct EntryStat {
    pub change_time: (u32, u32),
    pub modified: (u32, u32),
    pub inode: u32,
    pub size: u32,
}

/// Visits all entries in index order. `None` means the file is damaged or uses
/// a feature handled by the fallback; entries seen until then must be dropped.
pub(crate) fn for_each_entry(
    bytes: &[u8],
    hash_length: usize,
    mut visit: impl FnMut(&Entry<'_>),
) -> Option<()> {
    let end = bytes.len().checked_sub(hash_length)?;
    if bytes.get(..4)? != b"DIRC" {
        return None;
    }
    let version = u32_at(bytes, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = u32_at(bytes, 8)?;
    let body = bytes.get(..end)?;

    let mut offset = HEADER_LENGTH;
    // Version 4 stores each path as a change to the previous one.
    let mut previous = Vec::new();
    for _ in 0..count {
        let start = offset;
        let fixed = body.get(start..start + STAT_LENGTH + hash_length + 2)?;
        let object_id = &fixed[STAT_LENGTH..STAT_LENGTH + hash_length];
        let flags = u16_at(fixed, STAT_LENGTH + hash_length)?;
        offset += fixed.len();
        let mut extended = 0;
        if flags & FLAG_EXTENDED != 0 {
            if version < 3 {
                return None;
            }
            extended = u16_at(body, offset)?;
            if extended & !(EXTENDED_SKIP_WORKTREE | EXTENDED_INTENT_TO_ADD) != 0 {
                return None;
            }
            offset += 2;
        }

        let name_length = usize::from(flags & FLAG_NAME_LENGTH);
        let path = if version == 4 {
            let (strip, used) = offset_varint(body.get(offset..)?)?;
            offset += used;
            let suffix = until_nul(body.get(offset..)?)?;
            offset += suffix.len() + 1;
            previous.truncate(previous.len().checked_sub(strip)?);
            previous.extend_from_slice(suffix);
            previous.as_slice()
        } else {
            let name = body.get(offset..)?;
            let path = if name_length < usize::from(FLAG_NAME_LENGTH) {
                name.get(..name_length)?
            } else {
                until_nul(name)?
            };
            // One to eight NULs pad the entry to a multiple of eight bytes.
            offset = start + ((offset - start + path.len()) / 8 + 1) * 8;
            if body.get(offset - 1)? != &0 {
                return None;
            }
            path
        };
        if path.is_empty() || path.len().min(usize::from(FLAG_NAME_LENGTH)) != name_length {
            return None;
        }

        visit(&Entry {
            path,
            object_id,
            stat: EntryStat {
                change_time: (u32_at(fixed, 0)?, u32_at(fixed, 4)?),
                modified: (u32_at(fixed, 8)?, u32_at(fixed, 12)?),
                inode: u32_at(fixed, 20)?,
                size: u32_at(fixed, 36)?,
            },
            mode: u32_at(fixed, 24)?,
            stage: (flags >> 12 & 3) as u8,
            intent_to_add: extended & EXTENDED_INTENT_TO_ADD != 0,
        });
    }

    extensions_are_understood(body.get(offset..)?)
}

/// Extensions starting with an uppercase letter are optional caches. Others
/// change what the entries mean: `link` (split index) needs the fallback, and
/// `sdir` only announces the sparse directories the visitor already gets.
fn extensions_are_understood(mut bytes: &[u8]) -> Option<()> {
    while !bytes.is_empty() {
        let signature = bytes.get(..4)?;
        if !signature[0].is_ascii_uppercase() && signature != b"sdir" {
            return None;
        }
        let length = usize::try_from(u32_at(bytes, 4)?).ok()?;
        bytes = bytes.get(8..)?.get(length..)?;
    }
    Some(())
}

/// Git's "offset" variable-length integer, as in pack files.
fn offset_varint(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0_usize;
    for (index, byte) in bytes.iter().enumerate() {
        value = value
            .checked_mul(128)?
            .checked_add(usize::from(byte & 0x7f))?;
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
        value = value.checked_add(1)?;
    }
    None
}

fn until_nul(bytes: &[u8]) -> Option<&[u8]> {
    bytes.split(|byte| *byte == 0).next().filter(|name| {
        // `split` also yields an unterminated tail.
        name.len() < bytes.len()
    })
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let bytes = bytes.get(offset..offset + 4)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    let bytes = bytes.get(offset..offset + 2)?;
    Some(u16::from_be_bytes(bytes.try_into().ok()?))
}
