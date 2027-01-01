//! What ranking needs to know about files: whether they pass the filter, hold tests, and how close
//! they are to the search origin.

use std::{path::Path, sync::OnceLock};

use rayon::prelude::*;
use regex::Regex;

use crate::index::{
    Index,
    format::{CorruptIndex, Decoded, FILES_PER_CHUNK, Section},
};

const COMPONENT_BITS: u32 = 11;
const MAX_COMPONENTS: usize = (1 << COMPONENT_BITS) - 1;
/// No key is larger.
pub(super) const MAX_FILE_KEY: u32 = (1 << (2 * COMPONENT_BITS + 1)) - 1;

/// Keys are the lowest 23 bits of a rank, larger is better: production code before tests, then more
/// path components shared with the origin, then less depth below it. They are worked out for chunks
/// of files on first use, because most queries need few of them.
pub(super) struct FileKeys<'a> {
    index: &'a Index,
    from: &'a Path,
    origins: Vec<Origin<'a>>,
    /// Keys by path chunk, or `None` if it is damaged.
    chunks: Vec<OnceLock<Option<Vec<u32>>>>,
    /// Whether files are searched, unless all of them are.
    searched: Option<Vec<bool>>,
}

fn file_key(is_test: bool, (shared, depth): (usize, usize)) -> u32 {
    // Operating systems limit paths to fewer components than fit here.
    u32::from(!is_test) << (2 * COMPONENT_BITS)
        | (shared.min(MAX_COMPONENTS) as u32) << COMPONENT_BITS
        | (MAX_COMPONENTS - depth.min(MAX_COMPONENTS)) as u32
}

impl<'a> FileKeys<'a> {
    pub(super) fn new(index: &'a Index, from: &'a Path, filter: Option<&Regex>) -> Decoded<Self> {
        let from = if from.is_file() {
            from.parent().unwrap_or(from)
        } else {
            from
        };
        let chunks = index.chunks(Section::Paths).len();
        let searched = match filter {
            Some(filter) => Some(
                (0..chunks)
                    .into_par_iter()
                    .map(|chunk| {
                        let mut searched = Vec::with_capacity(FILES_PER_CHUNK);
                        index.path_chunk(chunk)?.for_each(|_, _, path| {
                            searched.push(filter.is_match(text(path)?));
                            Ok(())
                        })?;
                        Ok(searched)
                    })
                    .collect::<Decoded<Vec<_>>>()?
                    .concat(),
            ),
            None => None,
        };
        Ok(Self {
            index,
            from,
            origins: index
                .repositories()
                .iter()
                .map(|repository| Origin::new(from, Path::new(&repository.root)))
                .collect(),
            chunks: (0..chunks).map(|_| OnceLock::new()).collect(),
            searched,
        })
    }

    pub(super) fn is_searched(&self, file: u32) -> bool {
        match &self.searched {
            Some(searched) => searched[file as usize],
            None => true,
        }
    }

    pub(super) fn key(&self, file: u32) -> Decoded<u32> {
        let (chunk, position) = (
            file as usize / FILES_PER_CHUNK,
            file as usize % FILES_PER_CHUNK,
        );
        self.chunks[chunk]
            .get_or_init(|| self.chunk_keys(chunk).ok())
            .as_ref()
            .map(|keys| keys[position])
            .ok_or(CorruptIndex("unreadable paths"))
    }

    fn chunk_keys(&self, chunk: usize) -> Decoded<Vec<u32>> {
        let mut keys = Vec::with_capacity(FILES_PER_CHUNK);
        // Files are sorted, so neighbours mostly share their directory.
        let mut directory_length = 0;
        let mut last = None;
        let (mut repository, mut run_end) = (0, 0);
        let paths = self.index.path_chunk(chunk)?;
        paths.for_each(|position, shared, path| {
            let file = (chunk * FILES_PER_CHUNK + position) as u32;
            if file >= run_end {
                (repository, run_end) = self.index.run_of(file);
            }
            let length = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
            let (in_tests, proximity) = match last {
                Some((same, known))
                    if same == repository && length == directory_length && shared >= length =>
                {
                    known
                }
                _ => {
                    let directory = text(&path[..length])?;
                    let proximity =
                        self.origins[repository as usize].proximity(self.from, directory);
                    (is_test_directory(directory), proximity)
                }
            };
            directory_length = length;
            last = Some((repository, (in_tests, proximity)));
            keys.push(file_key(
                in_tests || is_test_file(&path[length..]),
                proximity,
            ));
            Ok(())
        })?;
        Ok(keys)
    }

    /// Leaves out the files of all other repositories.
    pub(super) fn retain_repositories(&mut self, keep: impl Fn(u32) -> bool) {
        let header = &self.index.header;
        let searched = self
            .searched
            .get_or_insert_with(|| vec![true; header.files]);
        let mut start = 0;
        for &(repository, files) in &header.runs {
            let end = start + files as usize;
            if !keep(repository) {
                searched[start..end].fill(false);
            }
            start = end;
        }
    }
}

fn text(bytes: &[u8]) -> Decoded<&str> {
    std::str::from_utf8(bytes).map_err(|_| CorruptIndex("text is not UTF-8"))
}

/// Production code wins ties against its tests. Matches a `test`/`tests` directory or a file stem
/// ending in `test`, `tests`, or `spec`, which covers the C#, Rust, and TypeScript conventions.
#[cfg(test)]
fn is_test_path(relative_path: &str) -> bool {
    let (directories, file) = relative_path
        .rsplit_once('/')
        .unwrap_or(("", relative_path));
    is_test_file(file.as_bytes()) || is_test_directory(directories)
}

fn is_test_file(file: &[u8]) -> bool {
    let stem = match file.iter().rposition(|byte| *byte == b'.') {
        Some(dot) => &file[..dot],
        None => file,
    };
    [b"test".as_slice(), b"tests", b"spec"]
        .iter()
        .any(|suffix| {
            stem.len()
                .checked_sub(suffix.len())
                .is_some_and(|start| stem[start..].eq_ignore_ascii_case(suffix))
        })
}

fn is_test_directory(directories: &str) -> bool {
    directories.split('/').any(|directory| {
        directory.eq_ignore_ascii_case("test") || directory.eq_ignore_ascii_case("tests")
    })
}

/// Vicinity of a directory to the search origin, best first: how many leading path components the
/// two share, then - only for results inside the origin's own subtree - how far below it they sit.
/// Results outside that subtree compare equal, so an unrelated repository is never preferred just
/// for sitting at a shallower path than another.
fn proximity(from: &Path, directory: &Path) -> (usize, usize) {
    let from_components = from.components().collect::<Vec<_>>();
    let target_components = directory.components().collect::<Vec<_>>();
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

/// Where a repository lies relative to the search origin. Usually that settles the vicinity of all
/// its files without comparing their paths.
enum Origin<'a> {
    /// The origin is the repository or encloses it.
    Above {
        shared: usize,
        depth: usize,
    },
    /// The origin is further inside the repository.
    Inside {
        root: &'a Path,
    },
    Elsewhere {
        shared: usize,
    },
}

impl<'a> Origin<'a> {
    fn new(from: &Path, root: &'a Path) -> Self {
        let (shared, depth) = proximity(from, root);
        if shared == from.components().count() {
            Self::Above { shared, depth }
        } else if from.starts_with(root) {
            Self::Inside { root }
        } else {
            Self::Elsewhere { shared }
        }
    }

    /// `directory` is relative to the repository, as Git writes it.
    fn proximity(&self, from: &Path, directory: &str) -> (usize, usize) {
        match self {
            Self::Above { shared, depth } => {
                let below = directory.split('/').filter(|part| !part.is_empty()).count();
                (*shared, depth + below)
            }
            Self::Inside { root } => proximity(from, &root.join(directory)),
            Self::Elsewhere { shared } => (*shared, 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proximity_prefers_nearby_directories_without_penalizing_deep_unrelated_ones() {
        let from = Path::new("/code/shop/api");
        let inside = proximity(from, Path::new("/code/shop/api/db"));
        let nearer = proximity(from, Path::new("/code/shop/api"));
        let outside = proximity(from, Path::new("/code/other/db"));
        let deeply_outside = proximity(from, Path::new("/code/other/a/b/c/d"));

        assert_eq!(nearer.0, inside.0);
        assert!(nearer.1 < inside.1, "closer inside the origin wins");
        assert!(inside.0 > outside.0, "sharing more of the origin wins");
        // Unrelated results compare equal, so later tie-breakers decide instead of path depth.
        assert_eq!(outside, deeply_outside);
        assert!(file_key(false, nearer) > file_key(false, inside));
        assert!(file_key(false, inside) > file_key(false, outside));
        assert!(file_key(false, outside) > file_key(true, nearer));
    }

    #[test]
    fn repositories_settle_proximity_like_a_full_comparison() {
        for from in [
            "/",
            "/code",
            "/code/shop",
            "/code/shop/api",
            "/code/shop/api/v1",
            "/other",
        ] {
            for root in ["/code", "/code/shop", "/code/shops", "/elsewhere/shop"] {
                for directory in ["", "api", "api/v1", "api/v1/deep", "web/api"] {
                    let (from, root) = (Path::new(from), Path::new(root));
                    assert_eq!(
                        Origin::new(from, root).proximity(from, directory),
                        proximity(from, &root.join(directory)),
                        "{from:?} {root:?} {directory}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_paths_are_recognized_without_flagging_similar_names() {
        assert!(is_test_path("tests/OrderApi.Tests/OrderDownloaderTests.cs"));
        assert!(is_test_path("src/Common/PriceUploaderTest.cs"));
        assert!(is_test_path("src/search/index_test.rs"));
        assert!(is_test_path("src/app/order.spec.ts"));
        assert!(!is_test_path("src/Common/LatestPrices.cs"));
        assert!(!is_test_path("src/Common/TestContainerFactory.cs"));
    }
}
