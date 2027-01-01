//! Decides from file metadata whether a file can have changed.

use std::{
    fs::Metadata,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::git::index_file::EntryStat;

/// Coarsest timestamp of the file systems in use (FAT). A file changed later
/// than this before a scan could change again without getting a new timestamp.
const TIMESTAMP_GRANULARITY: Duration = Duration::from_secs(2);

/// The moment before a scan looked at anything.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScanStart(Duration);

impl ScanStart {
    pub fn now() -> Self {
        // A clock before 1970 makes every file unsettled, which is only slow.
        Self(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default(),
        )
    }

    #[cfg(test)]
    pub fn after(self, delay: Duration) -> Self {
        Self(self.0 + delay)
    }

    /// Whether any change since the scan started must show in the metadata.
    pub fn is_settled(self, metadata: &Metadata) -> bool {
        changed_at(metadata).is_some_and(|changed| changed + TIMESTAMP_GRANULARITY < self.0)
    }
}

/// Unix updates the change time on every modification and programs cannot set
/// it back, unlike the modification time.
#[cfg(unix)]
fn changed_at(metadata: &Metadata) -> Option<Duration> {
    use std::os::unix::fs::MetadataExt;
    Some(Duration::new(
        metadata.ctime().try_into().ok()?,
        metadata.ctime_nsec().try_into().ok()?,
    ))
}

#[cfg(not(unix))]
fn changed_at(metadata: &Metadata) -> Option<Duration> {
    metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()
}

/// Git's own test for a file that is unchanged since it was last compared.
/// Every recorded field must match: a mismatch costs one look at the content,
/// a wrong match would hide an edit.
#[cfg(unix)]
pub(crate) fn matches_index(metadata: &Metadata, entry: &EntryStat) -> bool {
    use std::os::unix::fs::MetadataExt;
    // The index stores the low 32 bits of every value.
    let time = |seconds: i64, nanoseconds: i64| (seconds as u32, nanoseconds as u32);
    metadata.len() as u32 == entry.size
        && time(metadata.mtime(), metadata.mtime_nsec()) == entry.modified
        && time(metadata.ctime(), metadata.ctime_nsec()) == entry.change_time
        && metadata.ino() as u32 == entry.inode
}

#[cfg(not(unix))]
pub(crate) fn matches_index(metadata: &Metadata, entry: &EntryStat) -> bool {
    metadata.len() as u32 == entry.size && modified(metadata) == Some(entry.modified)
}

/// Modification time in the form used by the index.
pub(crate) fn modified(metadata: &Metadata) -> Option<(u32, u32)> {
    let since_epoch = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((since_epoch.as_secs() as u32, since_epoch.subsec_nanos()))
}
