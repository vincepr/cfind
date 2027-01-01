//! Lists repositories and the identity of every tracked source file, opening
//! only files whose content cannot be known otherwise.

#[cfg(test)]
mod tests;

use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::{
    config::SupportedLanguage,
    directories::discover,
    git::{
        Repository, git_path,
        index_file::{self, EntryStat},
        native::{Environment, Location},
        subprocess,
    },
    language::has_minified_name,
    sha1,
    stamp::{self, ScanStart},
};

/// Files checked by one parallel task.
const FILES_PER_TASK: usize = 256;

/// Names the bytes of a file, across paths and repositories. Files with equal
/// identifiers have equal content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContentId {
    /// The blob id, cut to the length of a SHA-1.
    pub hash: [u8; 20],
    /// Size in the worktree. Checkout filters such as line-ending conversion or
    /// Git LFS can produce different files from the same blob.
    pub size: u32,
}

impl ContentId {
    pub fn of(content: &[u8]) -> Self {
        Self {
            hash: sha1::blob_id(content),
            size: content.len() as u32,
        }
    }

    /// Short form for comparing one file with its own earlier version.
    pub fn stamp(&self) -> u64 {
        let [a, b, c, d, e, f, g, h, ..] = self.hash;
        u64::from_le_bytes([a, b, c, d, e, f, g, h]) ^ u64::from(self.size)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceFile<'a> {
    /// Relative to the repository, separated by `/`.
    pub path: &'a str,
    pub language: SupportedLanguage,
    pub content: ContentId,
}

/// The source files of one repository sorted by path, without an allocation
/// per file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SourceFiles {
    paths: String,
    records: Vec<Record>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Record {
    path_end: u32,
    content: ContentId,
    language: SupportedLanguage,
}

impl SourceFiles {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<SourceFile<'_>> {
        let record = self.records.get(index)?;
        let start = match index {
            0 => 0,
            _ => self.records[index - 1].path_end as usize,
        };
        Some(SourceFile {
            path: &self.paths[start..record.path_end as usize],
            language: record.language,
            content: record.content,
        })
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = SourceFile<'_>> {
        let mut start = 0;
        self.records.iter().map(move |record| {
            let path = &self.paths[start..record.path_end as usize];
            start = record.path_end as usize;
            SourceFile {
                path,
                language: record.language,
                content: record.content,
            }
        })
    }

    /// `None` when the paths of one repository exceed 4 GiB.
    fn push(&mut self, file: SourceFile<'_>) -> Option<()> {
        let path_end = u32::try_from(self.paths.len() + file.path.len()).ok()?;
        self.paths.push_str(file.path);
        self.records.push(Record {
            path_end,
            content: file.content,
            language: file.language,
        });
        Some(())
    }
}

#[derive(Debug)]
pub struct ScannedRepository {
    pub repository: Repository,
    pub files: SourceFiles,
}

/// How much work the scan could not avoid.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    /// Files opened to identify their content.
    pub files_read: usize,
    /// Repositories that only the `git` command could read.
    pub git_fallbacks: usize,
}

#[derive(Debug)]
pub struct Scan {
    /// Sorted by root.
    pub repositories: Vec<ScannedRepository>,
    pub stats: ScanStats,
    started: ScanStart,
}

impl Scan {
    /// Reads a file for parsing, together with the identity of these very
    /// bytes, which differs from the scanned one if the file changed since.
    pub fn read(
        &self,
        repository: &Repository,
        file: &SourceFile<'_>,
    ) -> io::Result<(Vec<u8>, ContentId)> {
        let (content, metadata) = read_with_metadata(&repository.root.join(file.path))?;
        let is_unchanged =
            self.started.is_settled(&metadata) && content.len() as u32 == file.content.size;
        let id = if is_unchanged {
            file.content
        } else {
            ContentId::of(&content)
        };
        Ok((content, id))
    }

    /// Whether a file certainly still has the content it was listed with.
    pub fn is_unchanged(&self, repository: &Repository, file: &SourceFile<'_>) -> bool {
        fs::metadata(repository.root.join(file.path)).is_ok_and(|metadata| {
            self.started.is_settled(&metadata) && metadata.len() as u32 == file.content.size
        })
    }
}

/// Finds all repositories below `root`, and the one around it if any, with
/// their tracked files of the given languages.
pub fn scan(root: &Path, languages: &[SupportedLanguage]) -> Result<Scan> {
    scan_from(ScanStart::now(), root, languages)
}

fn scan_from(started: ScanStart, root: &Path, languages: &[SupportedLanguage]) -> Result<Scan> {
    let (environment, roots) = rayon::join(Environment::load, || discover(root));
    let environment = environment.as_ref();
    let mut roots = roots?;
    let counters = Counters::default();
    if let Some(top) = enclosing_repository(root, environment)
        && !roots.contains(&top)
    {
        roots.push(top);
    }
    roots.sort_unstable();
    let repositories = roots
        .into_par_iter()
        .with_max_len(1)
        .map(|root| {
            let repository = match environment.and_then(|environment| environment.read(&root)) {
                Some(repository) => repository,
                None => {
                    counters.git_fallbacks.fetch_add(1, Ordering::Relaxed);
                    match subprocess::repository(&root)? {
                        Some(repository) => repository,
                        None => return Ok(None),
                    }
                }
            };
            let lister = Lister {
                repository: &repository,
                languages,
                counters: &counters,
            };
            let files = lister
                .files()
                .with_context(|| format!("could not list source files in {}", root.display()))?;
            Ok(Some(ScannedRepository { repository, files }))
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>>>()?;
    Ok(Scan {
        repositories,
        stats: ScanStats {
            files_read: counters.files_read.into_inner(),
            git_fallbacks: counters.git_fallbacks.into_inner(),
        },
        started,
    })
}

/// The repository whose worktree contains the search root.
fn enclosing_repository(root: &Path, environment: Option<&Environment>) -> Option<PathBuf> {
    // Git only looks at directories that contain `.git`, unless redirected by
    // its environment or inside of a bare repository, which has no worktree.
    let marked = root
        .ancestors()
        .find(|directory| fs::symlink_metadata(directory.join(".git")).is_ok());
    if let Some(environment) = environment
        && marked.is_none_or(|marked| marked == root && environment.read(root).is_some())
    {
        return None;
    }
    let top = subprocess::top_level(root)?;
    (top.starts_with(root) || root.starts_with(&top)).then_some(top)
}

#[derive(Default)]
struct Counters {
    files_read: AtomicUsize,
    git_fallbacks: AtomicUsize,
}

/// A tracked source file that may be missing from the worktree.
struct Candidate {
    path_end: u32,
    language: SupportedLanguage,
    /// What the index claims, unless it cannot be trusted for this file.
    indexed: Option<(EntryStat, [u8; 20])>,
}

#[derive(Default)]
struct Candidates {
    paths: String,
    files: Vec<Candidate>,
}

struct Lister<'a> {
    repository: &'a Repository,
    languages: &'a [SupportedLanguage],
    counters: &'a Counters,
}

impl Lister<'_> {
    fn files(&self) -> Result<SourceFiles> {
        let native = match &self.repository.location {
            Some(location) => self.candidates(location)?,
            None => None,
        };
        let candidates = match native {
            Some(candidates) => candidates,
            None => {
                if self.repository.location.is_some() {
                    self.counters.git_fallbacks.fetch_add(1, Ordering::Relaxed);
                }
                self.candidates_from_git()?
            }
        };

        let chunks = candidates
            .files
            .par_chunks(FILES_PER_TASK)
            .enumerate()
            .map(|(chunk, files)| {
                let mut start = match chunk {
                    0 => 0,
                    _ => candidates.files[chunk * FILES_PER_TASK - 1].path_end as usize,
                };
                let mut identified = Vec::with_capacity(files.len());
                for file in files {
                    let relative = &candidates.paths[start..file.path_end as usize];
                    start = file.path_end as usize;
                    let path = self.repository.root.join(relative);
                    identified.extend(self.identify(&path, relative, file)?);
                }
                Ok(identified)
            })
            .collect::<Result<Vec<_>>>()?;

        let mut files = SourceFiles::default();
        files.paths.reserve_exact(candidates.paths.len());
        files.records.reserve_exact(candidates.files.len());
        for file in chunks.into_iter().flatten() {
            files.push(file).context("too many source files")?;
        }
        Ok(files)
    }

    /// `None` when the index file needs Git's help.
    fn candidates(&self, location: &Location) -> Result<Option<Candidates>> {
        let (bytes, metadata) = match read_with_metadata(&location.git_directory.join("index")) {
            Ok(read) => read,
            // Nothing was ever staged.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(Candidates::default()));
            }
            Err(_) => return Ok(None),
        };
        let Some(index_modified) = stamp::modified(&metadata) else {
            return Ok(None);
        };
        let mut candidates = Candidates::default();
        let mut error = None;
        let mut is_usual = true;
        let mut previous_path = Vec::new();
        let mut previous_stage = 0;
        let parsed = index_file::for_each_entry(&bytes, location.hash_length, |entry| {
            let is_sorted = match previous_path.as_slice().cmp(entry.path) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Equal => previous_stage < entry.stage,
                std::cmp::Ordering::Greater => false,
            };
            previous_path.clear();
            previous_path.extend_from_slice(entry.path);
            previous_stage = entry.stage;
            is_usual &= is_sorted;
            if entry.is_sparse_directory() {
                // Git lists the files below once the directory exists again.
                is_usual &= std::str::from_utf8(entry.path)
                    .is_ok_and(|path| !self.repository.root.join(path).exists());
                return;
            }
            let path = match git_path(entry.path, &self.repository.root) {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(unreadable) => {
                    error.get_or_insert(unreadable);
                    return;
                }
            };
            if entry.stage != 0 || entry.is_gitlink() {
                return;
            }
            let mut hash = [0; 20];
            hash.copy_from_slice(&entry.object_id[..20]);
            // A file changed in the same instant as the index may have been
            // compared before the change. Git also marks entries that it knows
            // to be stale by recording the size of an empty file.
            let is_trusted = entry.is_regular_file()
                && !entry.intent_to_add
                && entry.stat.modified < index_modified
                && (entry.stat.size != 0 || entry.is_empty_blob());
            let indexed = is_trusted.then_some((entry.stat, hash));
            is_usual &= self.add(&mut candidates, path, indexed).is_some();
        });
        if parsed.is_none() || !is_usual {
            return Ok(None);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(Some(candidates)),
        }
    }

    fn candidates_from_git(&self) -> Result<Candidates> {
        let mut paths = subprocess::tracked_files(&self.repository.root)?;
        paths.sort_unstable();
        let mut candidates = Candidates::default();
        for path in &paths {
            self.add(&mut candidates, path, None)
                .context("too many source files")?;
        }
        Ok(candidates)
    }

    fn add(
        &self,
        candidates: &mut Candidates,
        path: &str,
        indexed: Option<(EntryStat, [u8; 20])>,
    ) -> Option<()> {
        let Some(language) = SupportedLanguage::from_path(Path::new(path)) else {
            return Some(());
        };
        if self.languages.contains(&language) && !has_minified_name(path, language) {
            candidates.paths.push_str(path);
            candidates.files.push(Candidate {
                path_end: u32::try_from(candidates.paths.len()).ok()?,
                language,
                indexed,
            });
        }
        Some(())
    }

    /// `None` when there is no file to index at this path.
    fn identify<'a>(
        &self,
        path: &Path,
        relative: &'a str,
        candidate: &Candidate,
    ) -> Result<Option<SourceFile<'a>>> {
        let Ok(mut metadata) = fs::symlink_metadata(path) else {
            return Ok(None);
        };
        let identified = |content| {
            Ok(Some(SourceFile {
                path: relative,
                language: candidate.language,
                content,
            }))
        };
        if metadata.is_symlink() {
            // The blob names the target, but the content behind it is indexed.
            match fs::metadata(path) {
                Ok(target) => metadata = target,
                Err(_) => return Ok(None),
            }
        } else if let Some((stat, hash)) = candidate.indexed
            && metadata.is_file()
            && stamp::matches_index(&metadata, &stat)
        {
            let size = stat.size;
            return identified(ContentId { hash, size });
        }
        if !metadata.is_file() {
            return Ok(None);
        }

        self.counters.files_read.fetch_add(1, Ordering::Relaxed);
        match read_with_metadata(path) {
            Ok((content, _)) => identified(ContentId::of(&content)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
        }
    }
}

/// The metadata describes the file as it was after reading the last byte.
fn read_with_metadata(path: &Path) -> io::Result<(Vec<u8>, Metadata)> {
    let mut file = File::open(path)?;
    let mut content = Vec::with_capacity(file.metadata()?.len() as usize + 1);
    file.read_to_end(&mut content)?;
    Ok((content, file.metadata()?))
}
