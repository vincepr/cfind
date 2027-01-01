//! Builds the index of a workspace and decides when it has to be rebuilt. The submodules own the
//! file format: `builder` collects its content, `update` reuses an earlier index, `output` writes
//! the file, and `reader` opens it.

mod arena;
mod builder;
pub(crate) mod format;
mod interner;
mod names;
mod output;
mod reader;
mod record;
mod update;

#[cfg(test)]
pub(crate) use builder::content_stamp;
pub use builder::{CompleteIndex, ContentStamp, IndexBuilder, IndexMetadata, SourceEntry};
pub use format::{CorruptIndex, StoredRepository};
pub use reader::Index;
use reader::ensure_replaceable;
pub(crate) use reader::{DecodedBlob, FileBlobs, Names};

use builder::file_digest;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, OpenOptions},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::{
    config::Config,
    git::Repository,
    language::{self, Outline},
    scan::{ContentId, Scan, ScannedRepository, SourceFile, scan},
    waiting::{read_ahead, with_more_threads},
};

/// Size in bytes from which on only a few files are parsed at a time.
const LARGE_FILE: u32 = 1 << 20;

/// Limits of a group of files that is read at once.
const GROUP_BYTES: u32 = 256 << 10;
const GROUP_FILES: usize = 64;

#[derive(Debug, Default)]
pub struct IndexStats {
    pub repositories: usize,
    pub tracked_source_files: usize,
    /// Files whose contents were read for their symbols rather than carried over from the previous
    /// index or from an identical file.
    pub parsed_files: usize,
    pub symbols: u64,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    Missing,
    ConfigurationMismatch,
    Fresh,
    Warn,
    Rebuild,
}

impl From<&Repository> for StoredRepository {
    fn from(repository: &Repository) -> Self {
        Self {
            root: repository.root.to_string_lossy().into_owned(),
            remote: repository.remote.clone(),
            revision: repository.revision.clone(),
            branch: repository.branch.clone(),
            origin_branch: repository.origin_branch.clone(),
            current_branch: repository.current_branch.clone(),
            last_fetch_at: repository.last_fetch_at,
        }
    }
}

/// Builds an index beside the current one and then replaces it. Files whose contents are unchanged
/// since the current index are not parsed again.
pub fn rebuild(config: &Config) -> Result<IndexStats> {
    let previous = Index::open(&config.index_path).ok();
    match build(config, previous) {
        // The header was fine, but something else is not.
        Err(error) if error.is::<CorruptIndex>() => rebuild_from_scratch(config),
        result => result,
    }
}

/// Like `rebuild`, without using the current index. An update copies most of that unseen, so this
/// is what repairs a damaged one.
pub fn rebuild_from_scratch(config: &Config) -> Result<IndexStats> {
    build(config, None)
}

fn build(config: &Config, previous: Option<Index>) -> Result<IndexStats> {
    let started = Instant::now();
    ensure_replaceable(&config.index_path)?;
    let languages = config.languages.iter().copied().collect::<Vec<_>>();
    let scan = with_more_threads(|| scan(&config.root, &languages))?;
    let metadata = IndexMetadata {
        root: config.root.to_string_lossy().into_owned(),
        languages: configured_languages(config),
        created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
    };
    let repositories = scan
        .repositories
        .iter()
        .map(|scanned| (&scanned.repository).into())
        .collect::<Vec<StoredRepository>>();
    let mut stats = IndexStats {
        repositories: repositories.len(),
        tracked_source_files: scan
            .repositories
            .iter()
            .map(|scanned| scanned.files.len())
            .sum(),
        ..IndexStats::default()
    };
    let temporary = TemporaryIndex::beside(&config.index_path)?;
    let written = match &previous {
        Some(previous) if is_unchanged(previous, &scan, stats.tracked_source_files) => {
            copy_index(previous, repositories, &metadata, &temporary.0)
        }
        _ => index_files(scan, repositories, previous, &metadata, &temporary.0),
    };
    (stats.symbols, stats.parsed_files) = written?;
    replace_index(&temporary.0, &config.index_path)?;
    stats.elapsed_ms = started.elapsed().as_millis();
    Ok(stats)
}

/// Whether the index holds exactly the scanned files. Needs only its header.
fn is_unchanged(index: &Index, scan: &Scan, files: usize) -> bool {
    let digest = || {
        scan.repositories
            .par_iter()
            .map(|scanned| {
                let root = scanned.repository.root.to_string_lossy();
                let files = scanned.files.iter();
                files.fold(0_u64, |sum, file| {
                    sum.wrapping_add(file_digest(&root, file.path, file.content.stamp()))
                })
            })
            .reduce(|| 0, u64::wrapping_add)
    };
    index.file_count() == files && index.header.digest == digest()
}

/// Writes an index of the same files again, with what is now known about their repositories.
/// Returns the number of symbols and of parsed files.
fn copy_index(
    index: &Index,
    repositories: Vec<StoredRepository>,
    metadata: &IndexMetadata,
    path: &Path,
) -> Result<(u64, usize)> {
    let mut header = index.header.clone();
    let numbers = repositories
        .iter()
        .zip(0..)
        .map(|(repository, number)| (&*repository.root, number))
        .collect::<HashMap<_, _>>();
    for (repository, _) in &mut header.runs {
        // Equal files are in equal repositories, but others can have come or gone.
        *repository = *numbers
            .get(&*header.repositories[*repository as usize].root)
            .ok_or(CorruptIndex("a repository is missing"))?;
    }
    header.repositories = repositories;
    header.root.clone_from(&metadata.root);
    header.languages.clone_from(&metadata.languages);
    header.created_at = metadata.created_at;
    output::write_copy(path, header, index)?;
    Ok((index.symbol_count(), 0))
}

/// Parses what `previous` does not hold and writes the new index. Returns the number of symbols and
/// of parsed files.
fn index_files(
    scan: Scan,
    repositories: Vec<StoredRepository>,
    previous: Option<Index>,
    metadata: &IndexMetadata,
    path: &Path,
) -> Result<(u64, usize)> {
    let files = scan
        .repositories
        .iter()
        .zip(0..)
        .flat_map(|(scanned, repository)| {
            let files = scanned.files.iter().zip(0..);
            files.map(move |(file, number)| SourceEntry {
                repository,
                number,
                path: file.path,
                stamp: file.content.stamp(),
            })
        });
    let builder = IndexBuilder::new(repositories, files, previous);
    let parsed_files = AtomicUsize::new(0);
    let source = |entry| {
        let (repository, number) = builder.source(entry);
        let ScannedRepository { repository, files } = &scan.repositories[repository as usize];
        files.get(number as usize).map(|file| (repository, file))
    };
    let read = |entry| source(entry).map(|(repository, file)| scan.read(repository, &file));
    // Returns what the parsed contents were, or `None` if the file is gone.
    let parse = |entry, read: Option<io::Result<(Vec<u8>, ContentId)>>| {
        let (Some((repository, file)), Some(read)) = (source(entry), read) else {
            return Ok(None);
        };
        let add = || {
            let (source, content) = match read {
                Ok(read) => read,
                // Deleted since the scan.
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).with_context(|| format!("could not read {}", file.path));
                }
            };
            parsed_files.fetch_add(1, Ordering::Relaxed);
            let path = repository.root.join(file.path);
            let source = language::decode(&source);
            let outline = if language::is_minified(&source, file.language) {
                Outline::default()
            } else {
                language::outline(&source, file.language, Some(&path))?
            };
            let separator = language::qualification_separator(file.language);
            builder.add_outline(entry, content.stamp(), &outline, separator)?;
            Ok(Some(content))
        };
        add().with_context(|| format!("could not index repository {}", repository.root.display()))
    };
    let copies = Copies::find(&builder, source);
    let index = |entry, read_entry| -> Result<()> {
        let parsed = parse(entry, read_entry)?;
        for &copy in copies.of(entry) {
            let is_same = source(copy).is_some_and(|(repository, file)| {
                parsed == Some(file.content) && scan.is_unchanged(repository, &file)
            });
            if is_same {
                builder.add_copy(copy, entry);
            } else {
                parse(copy, read(copy))?;
            }
        }
        Ok(())
    };
    // Generated files can be huge, and several of the largest at a time could take more memory than
    // everything else. So one thread starts with them from the largest down, and one from the
    // smallest up.
    let size = |entry| source(entry).map_or(0, |(_, file)| file.content.size);
    let originals = || builder.missing().filter(|entry| !copies.contains(*entry));
    let mut large_files = originals()
        .filter(|entry| size(*entry) >= LARGE_FILE)
        .collect::<Vec<_>>();
    large_files.sort_by_key(|entry| size(*entry));
    let large_files = Mutex::new(VecDeque::from(large_files));
    let index_large = |next: fn(&mut VecDeque<usize>) -> Option<usize>| {
        // Not a `while let`, which would hold the lock while parsing.
        loop {
            let entry = next(&mut large_files.lock().unwrap_or_else(PoisonError::into_inner));
            let Some(entry) = entry else {
                return Ok(());
            };
            index(entry, read(entry))?;
        }
    };
    let small_files = originals()
        .filter(|entry| size(*entry) < LARGE_FILE)
        .collect::<Vec<_>>();
    read_ahead(
        &groups_to_read(&small_files, size),
        |thread| match thread {
            0 => index_large(VecDeque::pop_back),
            1 => index_large(VecDeque::pop_front),
            _ => Ok(()),
        },
        read,
        index,
    )?;
    let index = builder.complete()?;
    // Writing the index needs the memory.
    drop(scan);
    let symbols = index.write(path, metadata)?;
    Ok((symbols, parsed_files.into_inner()))
}

/// Splits files into groups that are read and parsed together. A file ends its group if that got
/// large, so that what is read ahead takes little memory.
fn groups_to_read(files: &[usize], size: impl Fn(usize) -> u32) -> Vec<&[usize]> {
    let mut read = 0;
    let mut count = 0;
    files
        .split_inclusive(|file| {
            read += size(*file);
            count += 1;
            let is_full = read >= GROUP_BYTES || count == GROUP_FILES;
            if is_full {
                (read, count) = (0, 0);
            }
            is_full
        })
        .collect()
}

/// Files to index that have the same contents as another one, such as vendored libraries.
struct Copies {
    /// The copies of each file that is parsed for all of them.
    groups: HashMap<usize, Vec<usize>>,
    copies: HashSet<usize>,
}

impl Copies {
    fn find<'a>(
        builder: &IndexBuilder<'_>,
        source: impl Fn(usize) -> Option<(&'a Repository, SourceFile<'a>)> + Sync,
    ) -> Self {
        let mut files = builder
            .missing()
            .filter_map(|entry| {
                let (_, file) = source(entry)?;
                // The extension can select a dialect.
                let extension = file.path.rsplit_once('.').map(|(_, extension)| extension);
                Some((file.content, extension, entry))
            })
            .collect::<Vec<_>>();
        files.par_sort_unstable();
        let groups = files
            .chunk_by(|left, right| (left.0, left.1) == (right.0, right.1))
            .filter(|group| group.len() > 1)
            .map(|group| {
                let copies = group[1..].iter().map(|(_, _, entry)| *entry);
                (group[0].2, copies.collect())
            })
            .collect::<HashMap<_, Vec<_>>>();
        let copies = groups.values().flatten().copied().collect();
        Self { groups, copies }
    }

    fn of(&self, original: usize) -> &[usize] {
        self.groups.get(&original).map_or(&[], Vec::as_slice)
    }

    fn contains(&self, entry: usize) -> bool {
        self.copies.contains(&entry)
    }
}

/// Changes only the recorded creation time, so that tests can age an index.
#[doc(hidden)]
pub fn set_created_at(path: &Path, created_at: u64) -> Result<()> {
    let index = Index::open(path)?;
    let mut header = index.header.clone();
    header.created_at = created_at;
    let temporary = TemporaryIndex::beside(path)?;
    output::write_copy(&temporary.0, header, &index)?;
    drop(index);
    replace_index(&temporary.0, path)
}

/// Path of an index that is being written. Removes what is still there in the end, also after a
/// panic.
struct TemporaryIndex(PathBuf);

impl TemporaryIndex {
    fn beside(index_path: &Path) -> Result<Self> {
        reserve_temporary_index_path(index_path).map(Self)
    }
}

impl Drop for TemporaryIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn reserve_temporary_index_path(index_path: &Path) -> Result<PathBuf> {
    if let Some(parent) = index_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create index directory {}", parent.display()))?;
    }
    let file_name = index_path
        .file_name()
        .context("index path must include a file name")?
        .to_string_lossy();
    // Killed runs leave their file behind, and in a container every run has the same process ID.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    for sequence in 0..1000 {
        let candidate = index_path.with_file_name(format!(
            ".{file_name}.tmp-{}-{}",
            std::process::id(),
            now + sequence
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not create temporary index at {}",
                        candidate.display()
                    )
                });
            }
        }
    }
    anyhow::bail!(
        "could not reserve a temporary index beside {}",
        index_path.display()
    )
}

/// Removes what an older version, whose index was an SQLite database, left beside it.
fn remove_index_sidecars(path: &Path) {
    let path = path.to_string_lossy();
    let _ = fs::remove_file(format!("{path}-wal"));
    let _ = fs::remove_file(format!("{path}-shm"));
}

#[cfg(not(target_os = "windows"))]
fn replace_index(temporary_path: &Path, index_path: &Path) -> Result<()> {
    fs::rename(temporary_path, index_path).with_context(|| {
        format!(
            "could not replace index at {} with completed index {}",
            index_path.display(),
            temporary_path.display()
        )
    })?;
    remove_index_sidecars(index_path);
    Ok(())
}

#[cfg(target_os = "windows")]
fn replace_index(temporary_path: &Path, index_path: &Path) -> Result<()> {
    let backup_path = index_path.with_extension("sqlite.cfind-backup");
    if index_path.exists() {
        fs::rename(index_path, &backup_path).with_context(|| {
            format!("could not move existing index at {}", index_path.display())
        })?;
    }
    if let Err(error) = fs::rename(temporary_path, index_path) {
        if backup_path.exists() {
            let _ = fs::rename(&backup_path, index_path);
        }
        return Err(error).with_context(|| {
            format!(
                "could not install completed index at {}",
                index_path.display()
            )
        });
    }
    remove_index_sidecars(index_path);
    if backup_path.exists() {
        let _ = fs::remove_file(&backup_path);
    }
    Ok(())
}

fn configured_languages(config: &Config) -> String {
    let mut languages = config
        .languages
        .iter()
        .map(|language| language.as_str())
        .collect::<Vec<_>>();
    languages.sort_unstable();
    languages.join(",")
}

pub fn index_state(path: &Path, config: &Config) -> Result<IndexState> {
    if !path.exists() {
        return Ok(IndexState::Missing);
    }
    let header = match Index::open(path) {
        Ok(index) => index.header,
        // Written by another version, or damaged: either way only a rebuild helps.
        Err(error) if error.is::<CorruptIndex>() => {
            ensure_replaceable(path)?;
            return Ok(IndexState::ConfigurationMismatch);
        }
        Err(error) => return Err(error),
    };
    if header.root != config.root.to_string_lossy()
        || header.languages != configured_languages(config)
    {
        return Ok(IndexState::ConfigurationMismatch);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let age = Duration::from_secs(now.saturating_sub(header.created_at));
    if config.stale_after.is_zero() {
        return Ok(IndexState::Fresh);
    }
    let rebuild_after = config.automatic_rebuild_after();
    if age > rebuild_after {
        Ok(IndexState::Rebuild)
    } else if age > config.stale_after {
        Ok(IndexState::Warn)
    } else {
        Ok(IndexState::Fresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Symbol,
        config::SupportedLanguage,
        language::{Declaration, Outline},
        search::{SearchOptions, collapsed_search},
    };
    use format::Section;
    use std::{collections::HashSet, panic};

    #[test]
    fn a_temporary_index_is_removed_even_after_a_panic() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.sqlite");
        let files = || fs::read_dir(directory.path()).unwrap().count();
        let result = panic::catch_unwind(|| {
            let _temporary = TemporaryIndex::beside(&path).unwrap();
            assert_eq!(files(), 1);
            panic::resume_unwind(Box::new(()));
        });
        assert!(result.is_err());
        assert_eq!(files(), 0);
    }

    fn test_config(root: &Path, stale_after: Duration) -> Config {
        Config {
            root: root.to_path_buf(),
            index_path: root.join("index.sqlite"),
            languages: HashSet::from([SupportedLanguage::Rust]),
            stale_after,
        }
    }

    #[test]
    fn missing_index_is_reported() {
        let temporary = tempfile::TempDir::new().unwrap();
        let config = test_config(temporary.path(), Duration::from_secs(6 * 60 * 60));
        assert_eq!(
            index_state(&config.index_path, &config).unwrap(),
            IndexState::Missing
        );
    }

    fn age_index(path: &Path, seconds: u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        set_created_at(path, now - seconds).unwrap();
    }

    #[test]
    fn index_age_controls_warning_and_rebuild_states() {
        let temporary = tempfile::TempDir::new().unwrap();
        let config = test_config(temporary.path(), Duration::from_secs(10));
        rebuild(&config).unwrap();
        let state = |config: &Config| index_state(&config.index_path, config).unwrap();
        assert_eq!(state(&config), IndexState::Fresh);
        age_index(&config.index_path, 11);
        assert_eq!(state(&config), IndexState::Warn);
        age_index(&config.index_path, 31);
        assert_eq!(state(&config), IndexState::Rebuild);

        let disabled_config = test_config(temporary.path(), Duration::ZERO);
        assert_eq!(state(&disabled_config), IndexState::Fresh);
    }

    #[test]
    fn other_formats_and_roots_do_not_match_the_configuration() {
        let temporary = tempfile::TempDir::new().unwrap();
        let config = test_config(temporary.path(), Duration::from_secs(60));
        rebuild(&config).unwrap();
        let mut other_root = config.clone();
        other_root.root = temporary.path().join("elsewhere");
        assert_eq!(
            index_state(&config.index_path, &other_root).unwrap(),
            IndexState::ConfigurationMismatch
        );
        for content in [
            b"SQLite format 3\0 and more".as_slice(),
            b"",
            b"\x89cfindix",
        ] {
            fs::write(&config.index_path, content).unwrap();
            assert_eq!(
                index_state(&config.index_path, &config).unwrap(),
                IndexState::ConfigurationMismatch
            );
        }
    }

    fn symbol(kind: &str, scope: [&str; 3], name: &str, lines: (usize, usize)) -> Symbol {
        let [namespace, outer, parent] = scope;
        let some = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        let parts = [namespace, outer, parent, name];
        let parts = parts.into_iter().filter(|part| !part.is_empty());
        Symbol {
            name: name.to_owned(),
            qualified_name: parts.collect::<Vec<_>>().join("."),
            kind: kind.to_owned(),
            namespace: some(namespace),
            parent: some(parent),
            start_line: lines.0,
            end_line: lines.1,
        }
    }

    /// Files with every way a scope can follow from the symbol before.
    fn fixture() -> Vec<(&'static str, Vec<Symbol>)> {
        let long = "VeryLong".repeat(70);
        vec![
            (
                "src/Block.cs",
                vec![
                    symbol("namespace", ["", "", ""], "Acme", (1, 90)),
                    symbol("class", ["Acme", "", ""], "Shop", (3, 40)),
                    symbol("constructor", ["Acme", "", "Shop"], "Shop", (5, 6)),
                    symbol("class", ["Acme", "", "Shop"], "Cart", (8, 30)),
                    symbol("class", ["Acme", "Shop", "Cart"], "Item", (9, 20)),
                    symbol("method", ["Acme", "Shop.Cart", "Item"], "Price", (10, 12)),
                    symbol("method", ["Acme", "Shop.Cart", "Item"], "Price", (12, 12)),
                    symbol("method", ["Acme", "", "Shop"], "Open", (35, 35)),
                    symbol("namespace", ["", "", ""], "Acme.Data", (50, 80)),
                    symbol("class", ["Acme.Data", "", ""], "Context", (51, 52)),
                    symbol("class", ["Acme", "", ""], "Last", (85, 85)),
                    symbol("class", ["", "", ""], "Global", (95, 99)),
                ],
            ),
            (
                "src/FileScoped.cs",
                vec![
                    symbol("namespace", ["", "", ""], "Acme", (1, 1)),
                    symbol("class", ["Acme", "", ""], "Shop", (3, 9)),
                    symbol("class", ["Acme", "", ""], &long, (11, 70_000)),
                ],
            ),
            (
                // Scopes that are not among the preceding symbols.
                "src/Fragment.cs",
                vec![
                    symbol("method", ["Acme", "Shop.Cart", "Item"], "Weigh", (4, 7)),
                    symbol("method", ["Acme", "Shop.Cart", "Item"], "Ship", (9, 9)),
                    symbol("method", ["", "", "Item"], "Return", (9, 12)),
                    symbol("class", ["Other", "", ""], "Pr\u{fc}fung", (20, 21)),
                ],
            ),
            ("src/Empty.cs", Vec::new()),
        ]
    }

    /// Repository root, path, stamp, and symbols.
    type File = (&'static str, String, u64, Vec<Symbol>);

    /// Every file twice, in two repositories.
    fn files() -> Vec<File> {
        let roots = ["/code/a", "/code/b"].into_iter();
        roots
            .flat_map(|root| fixture().into_iter().map(move |file| (root, file)))
            .zip(0..)
            .map(|((root, (path, symbols)), stamp)| (root, path.to_owned(), stamp, symbols))
            .collect()
    }

    /// Returns how many files `previous` did not have.
    fn write_index(path: &Path, files: &[File], previous: Option<Index>) -> Result<usize> {
        let mut roots = files.iter().map(|file| file.0).collect::<Vec<_>>();
        roots.sort_unstable();
        roots.dedup();
        let repository = |root: &&str| StoredRepository {
            root: (*root).to_owned(),
            ..StoredRepository::default()
        };
        let entries = files
            .iter()
            .zip(0..)
            .map(|((root, path, stamp, _), number)| SourceEntry {
                repository: roots.binary_search(root).unwrap() as u32,
                number,
                path,
                stamp: *stamp,
            });
        let builder = IndexBuilder::new(roots.iter().map(repository).collect(), entries, previous);
        let added = AtomicUsize::new(0);
        builder.missing().try_for_each(|file| {
            added.fetch_add(1, Ordering::Relaxed);
            let (_, _, stamp, symbols) = &files[builder.source(file).1 as usize];
            builder.add_symbols(file, *stamp, symbols)
        })?;
        builder.complete()?.write(path, &IndexMetadata::default())?;
        Ok(added.into_inner())
    }

    fn content(index: &Index) -> Vec<(String, String, Vec<Symbol>)> {
        let mut files = Vec::new();
        index
            .for_each_file(|repository, path, symbols| {
                files.push((repository.root.clone(), path.to_owned(), symbols.to_vec()));
            })
            .unwrap();
        files
    }

    fn expected_content(files: &[File]) -> Vec<(String, String, Vec<Symbol>)> {
        let mut expected = files
            .iter()
            .map(|(root, path, _, symbols)| ((*root).to_owned(), path.clone(), symbols.clone()))
            .collect::<Vec<_>>();
        expected.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        expected
    }

    #[test]
    fn stored_symbols_are_read_back_unchanged() {
        let temporary = tempfile::TempDir::new().unwrap();
        let path = temporary.path().join("index");
        write_index(&path, &files(), None).unwrap();
        let index = Index::open(&path).unwrap();
        assert_eq!((index.file_count(), index.symbol_count()), (8, 38));
        assert_eq!(index.header.blobs, 4, "equal files share their symbols");
        assert_eq!(content(&index), expected_content(&files()));
    }

    #[test]
    fn the_order_of_arrival_does_not_show() {
        let temporary = tempfile::TempDir::new().unwrap();
        let [first, second] = [false, true].map(|backwards| {
            let path = temporary.path().join(format!("index-{backwards}"));
            let mut files = files();
            if backwards {
                files.reverse();
            }
            write_index(&path, &files, None).unwrap();
            fs::read(path).unwrap()
        });
        assert!(first == second);
    }

    #[test]
    fn outlines_and_their_symbols_are_stored_alike() {
        let temporary = tempfile::TempDir::new().unwrap();
        let path = temporary.path().join("index");
        let mut state = 1_u64;
        let mut below = |limit: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(11);
            (state >> 33) as usize % limit
        };
        for round in 0..300 {
            let mut outline = Outline::default();
            // Some rounds nest deeper than qualified names reach.
            let (count, deep) = if round % 20 == 0 { (200, 40) } else { (15, 2) };
            for index in 0..count {
                let mut earlier = |wanted: bool| {
                    let found = (0..index).rev().filter(|index: &usize| {
                        let declaration: &Declaration<'_> = &outline.declarations[*index];
                        (declaration.kind == "namespace") == wanted
                    });
                    // Usually the latest, now and then any or none.
                    let position = if below(deep) > 0 { 0 } else { below(5) };
                    found.skip(position).map(|index| index as u32).next()
                };
                let (namespace, parent) = (earlier(true), earlier(false));
                let is_namespace = below(6) == 0;
                let parent = parent.filter(|_| !is_namespace);
                let start_line = index as u32 * 3 + below(4) as u32;
                outline.declarations.push(Declaration {
                    name: ["A", "B", "Shop", "Cart"][below(4)].into(),
                    kind: if is_namespace {
                        "namespace"
                    } else {
                        ["class", "method"][below(2)]
                    },
                    start_line,
                    end_line: start_line + below(20) as u32,
                    namespace,
                    parent,
                });
            }
            let separator = [".", "::"][round % 2];
            let repository = StoredRepository::default();
            let entry = SourceEntry {
                repository: 0,
                number: 0,
                path: "file",
                stamp: 0,
            };
            let builder = IndexBuilder::new(vec![repository], [entry], None);
            builder.add_outline(0, 0, &outline, separator).unwrap();
            let index = builder.complete().unwrap();
            index.write(&path, &IndexMetadata::default()).unwrap();
            let stored = content(&Index::open(&path).unwrap());
            for (stored, symbol) in stored[0].2.iter().zip(outline.to_symbols(separator)) {
                assert_eq!(*stored, symbol, "round {round}");
            }
            assert_eq!(stored[0].2.len(), count);
        }
    }

    /// Many files of distinct symbols, so that every section has several chunks.
    fn many_files() -> Vec<File> {
        let roots = ["/code/a", "/code/b", "/code/b/nested"];
        let mut files = Vec::new();
        for (number, root) in (0..240).zip(roots.iter().cycle()) {
            let mut symbols = vec![symbol(
                "class",
                ["", "", ""],
                &format!("Type{number}"),
                (1, 999),
            )];
            for member in 0..250 {
                let name = format!("Member{}", number * 1000 + member);
                let scope = ["", "", symbols[0].name.as_str()];
                symbols.push(symbol("method", scope, &name, (member + 2, member + 2)));
            }
            files.push((*root, format!("src/{number:03}.cs"), number as u64, symbols));
        }
        files
    }

    #[test]
    fn updates_hold_the_same_as_an_index_from_scratch() {
        let temporary = tempfile::TempDir::new().unwrap();
        let path = temporary.path().join("index");
        let mut files = many_files();
        write_index(&path, &files, None).unwrap();
        let chunks = |index: &Index| index.header.first_blobs.len();
        assert!(chunks(&Index::open(&path).unwrap()) > 3);

        let update = |files: &[File], parsed: usize| {
            let previous = Index::open(&path).unwrap();
            let next = temporary.path().join("next");
            assert_eq!(write_index(&next, files, Some(previous)).unwrap(), parsed);
            fs::rename(&next, &path).unwrap();
            let index = Index::open(&path).unwrap();
            // The nested repository comes where its directory would.
            let mut stored = content(&index);
            assert!(stored.is_sorted_by_key(|(root, path, _)| Path::new(root).join(path)));
            stored.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
            assert!(stored == expected_content(files));
            let kinds = index.kinds().join(" ");
            (kinds, index.header.names)
        };
        let (kinds, names) = update(&files, 0);
        assert_eq!(kinds, "class method");

        // The name of a method now encloses others.
        files[7].2 = 1000;
        files[7].3 = vec![
            symbol("record", ["", "", ""], "Member9001", (1, 9)),
            symbol("method", ["", "", "Member9001"], "Added", (2, 2)),
        ];
        let (kinds, more_names) = update(&files, 1);
        assert_eq!(kinds, "class method record");
        assert_eq!(more_names, names + 2);

        // The same names again, which are all known by now.
        files[8].2 = 1001;
        files[8].3 = files[7].3.clone();
        files[8].3[0].end_line += 1;
        let (_, same_names) = update(&files, 1);
        assert_eq!(same_names, more_names);

        // Files come, move, and go.
        files.remove(100);
        files[20].1 = "src/Moved.cs".to_owned();
        let extra = vec![symbol("enum", ["", "", ""], "Extra", (3, 4))];
        files.push(("/code/c", "Extra.cs".to_owned(), 5, extra));
        let (kinds, _) = update(&files, 2);
        assert_eq!(kinds, "class enum method record");

        files.retain(|(_, _, _, symbols)| !["record", "enum"].contains(&&*symbols[0].kind));
        let (kinds, _) = update(&files, 0);
        assert_eq!(kinds, "class method");
        files.clear();
        update(&files, 0);
    }

    #[test]
    fn updates_copy_what_did_not_change() {
        let temporary = tempfile::TempDir::new().unwrap();
        let [old, new] = ["old", "new"].map(|name| temporary.path().join(name));
        let mut files = many_files();
        write_index(&old, &files, None).unwrap();
        files[120].2 = 1000;
        files[120].3.pop();
        write_index(&new, &files, Some(Index::open(&old).unwrap())).unwrap();
        let [old, new] = [&old, &new].map(|path| Index::open(path).unwrap());
        for section in [Section::Symbols, Section::Lines, Section::Names] {
            let sizes = |index: &Index| {
                let chunks = index.chunks(section).iter();
                chunks.map(|chunk| chunk.compressed).collect::<Vec<_>>()
            };
            let (old, new) = (sizes(&old), sizes(&new));
            assert_eq!(old.len(), new.len());
            let changed = old.iter().zip(&new).filter(|(old, new)| old != new).count();
            assert!(changed <= 1, "{section:?}: {old:?} became {new:?}");
        }
    }

    #[test]
    fn inconsistent_qualified_names_are_rejected() {
        let temporary = tempfile::TempDir::new().unwrap();
        let mut wrong = symbol("class", ["Acme", "", ""], "Shop", (1, 1));
        wrong.qualified_name = "Acme.Store".to_owned();
        let files = [("/code", "a.cs".to_owned(), 0, vec![wrong])];
        let error = write_index(&temporary.path().join("index"), &files, None).unwrap_err();
        assert!(format!("{error:#}").contains("Acme.Store"), "{error:#}");
    }

    /// Reads everything there is in an index file.
    fn exercise(path: &Path) -> Result<()> {
        let index = Index::open(path)?;
        index.for_each_file(|_, _, _| {})?;
        for query in ["Shop", "AcmeItemPrice"] {
            collapsed_search(
                &index,
                &[query.to_owned()],
                SearchOptions::new(Path::new("/code"), 50),
            )?;
        }
        Ok(())
    }

    /// Updates an index that may be damaged, which may fail but not panic.
    fn update_damaged(path: &Path, output: &Path) {
        let Ok(index) = Index::open(path) else {
            return;
        };
        let mut files = files();
        files[1].2 = 1000;
        files[1].3.pop();
        if let Err(error) = write_index(output, &files, Some(index)) {
            assert!(error.is::<CorruptIndex>(), "{error:#}");
        }
    }

    #[test]
    fn damage_is_reported_and_never_panics() {
        let temporary = tempfile::TempDir::new().unwrap();
        let path = temporary.path().join("index");
        write_index(&path, &files(), None).unwrap();
        exercise(&path).unwrap();
        let intact = fs::read(&path).unwrap();
        let check = |content: &[u8]| {
            fs::write(&path, content).unwrap();
            if let Err(error) = exercise(&path) {
                assert!(error.is::<CorruptIndex>(), "{error:#}");
                return true;
            }
            false
        };
        for length in 0..intact.len() {
            assert!(check(&intact[..length]), "cut to {length} bytes");
        }
        for position in 0..intact.len() {
            let mut damaged = intact.clone();
            damaged[position] ^= 0x55;
            // Bits that zstd ignores may go unnoticed, but then nothing may have changed.
            check(&damaged);
            update_damaged(&path, &temporary.path().join("copy"));
        }
    }

    #[test]
    fn well_formed_frames_with_nonsense_inside_never_panic() {
        let temporary = tempfile::TempDir::new().unwrap();
        let path = temporary.path().join("index");
        write_index(&path, &files(), None).unwrap();
        let index = Index::open(&path).unwrap();
        for (section, chunks) in index.header.sections.iter().enumerate() {
            let raw = index.read_chunk(format::Section::ALL[section], 0).unwrap();
            assert_eq!(chunks.len(), 1);
            for position in 0..raw.len() {
                for value in [0, 1, raw[position].wrapping_add(1), 0x7f, 0xff] {
                    let mut raw = raw.clone();
                    raw[position] = value;
                    let mut body = Vec::new();
                    for other in format::Section::ALL {
                        let content = if other as usize == section {
                            raw.clone()
                        } else {
                            index.read_chunk(other, 0).unwrap()
                        };
                        body.push(vec![output::Chunk::new(content).unwrap()]);
                    }
                    let damaged = temporary.path().join("damaged");
                    let sections = body.try_into().ok().unwrap();
                    output::write(&damaged, index.header.clone(), sections, None).unwrap();
                    let _ = exercise(&damaged);
                    update_damaged(&damaged, &temporary.path().join("copy"));
                }
            }
        }
    }
}
