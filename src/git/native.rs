//! Reads repository metadata from the files in `.git`. It covers ordinary
//! repositories, linked worktrees and submodules. Whenever it meets something
//! else it returns `None`, and `git` itself answers instead.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use super::{
    Repository,
    config_file::{self, Entries},
    git_command, modified_seconds, subprocess,
};

/// Variables that make Git look somewhere else than in the repository.
const REDIRECTING_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_REFERENCE_BACKEND",
];

/// Where the Git data of a repository lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Location {
    /// Private to one worktree: HEAD, index, FETCH_HEAD.
    pub git_directory: PathBuf,
    /// Shared by linked worktrees: config, refs, objects.
    common_directory: PathBuf,
    /// Raw length of an object id: 20 for SHA-1, 32 for SHA-256.
    pub hash_length: usize,
}

/// What all repositories share: the configuration outside of them.
pub(crate) struct Environment {
    configuration: Entries,
    /// An `includeIf` could add remote or branch settings to some repositories.
    conditional_remotes: bool,
    owner: Option<u32>,
    /// Git was told to accept the repositories of other users as well.
    any_owner: bool,
}

impl Environment {
    /// `None` when no repository can be read natively in this environment.
    pub fn load() -> Option<Self> {
        if REDIRECTING_VARIABLES
            .iter()
            .any(|variable| env::var_os(variable).is_some())
        {
            return None;
        }
        // Git knows where the system configuration is and follows includes. A
        // path below a file is never a repository, which keeps repository
        // settings out. Nobody else can put one there either.
        let output = git_command()
            .args(["config", "--list", "--show-origin", "-z"])
            .env("GIT_DIR", env::current_exe().ok()?.join("no-repository"))
            .output();
        let configuration = match output {
            Ok(output) if output.status.success() => output.stdout,
            // Without any configuration file, or without Git.
            Ok(output) if output.stdout.is_empty() && output.stderr.is_empty() => Vec::new(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            _ => return None,
        };
        let text = String::from_utf8(configuration).ok()?;
        let mut fields = text.split_terminator('\0');
        let mut configuration = Entries::new();
        let mut conditional_remotes = false;
        while let Some(origin) = fields.next() {
            let (key, value) = config_file::list_entry(fields.next()?);
            conditional_remotes |=
                key.starts_with("includeif.") && !is_harmless_include(origin, value.as_deref());
            configuration.push((key, value));
        }
        Some(Self {
            any_owner: trusts_any_owner(&configuration),
            configuration,
            conditional_remotes,
            owner: current_user(),
        })
    }

    pub fn read(&self, root: &Path) -> Option<Repository> {
        let dot_git = root.join(".git");
        let file_type = fs::symlink_metadata(&dot_git).ok()?.file_type();
        let git_directory = if file_type.is_dir() {
            dot_git
        } else if file_type.is_file() {
            let pointer = fs::read_to_string(&dot_git).ok()?;
            root.join(
                pointer
                    .strip_prefix("gitdir: ")?
                    .trim_end_matches(['\n', '\r']),
            )
        } else {
            return None;
        };
        // Git refuses repositories of other users unless told otherwise. It
        // checks the exceptions for single repositories itself.
        if !self.any_owner && (!self.owns(root) || !self.owns(&git_directory)) {
            return None;
        }
        let common_directory = match read_optional(&git_directory.join("commondir"))? {
            Some(path) => git_directory.join(path.trim_end_matches(['\n', '\r'])),
            None => git_directory.clone(),
        };

        let mut configuration =
            config_file::parse(&fs::read(common_directory.join("config")).ok()?)?;
        if flag(&configuration, "extensions.worktreeconfig")?
            && let Some(text) = read_optional(&git_directory.join("config.worktree"))?
        {
            configuration.extend(config_file::parse(text.as_bytes())?);
        }
        let hash_length = supported_format(&configuration, &git_directory, root)?;
        for directory in ["objects", "refs"] {
            if !common_directory.join(directory).is_dir() {
                return None;
            }
        }

        let location = Location {
            git_directory,
            common_directory,
            hash_length,
        };
        let refs = References::open(&location)?;
        let (revision, current_branch) = refs.head()?;
        let origin_branch = refs.origin_branch()?;
        let tracked_branch = match (&origin_branch, &current_branch) {
            (None, Some(current)) if self.may_track(&configuration, current) => {
                subprocess::tracked_branch(root)
            }
            _ => None,
        };
        let remote = if self.conditional_remotes {
            subprocess::origin_url(root)
        } else {
            self.origin_url(&configuration, &location)?
        };
        // A clone creates the cached origin refs without creating FETCH_HEAD.
        // origin/HEAD's timestamp is therefore the best local clone-time
        // fallback until the first explicit fetch.
        let last_fetch_at =
            modified_seconds(&location.git_directory.join("FETCH_HEAD")).or_else(|| {
                modified_seconds(&location.common_directory.join("refs/remotes/origin/HEAD"))
            });
        Some(Repository {
            root: root.to_path_buf(),
            remote,
            revision,
            branch: origin_branch
                .clone()
                .or(tracked_branch)
                .or_else(|| current_branch.clone()),
            origin_branch,
            current_branch,
            last_fetch_at,
            location: Some(location),
        })
    }

    #[cfg(unix)]
    fn owns(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        self.owner.is_some() && fs::metadata(path).ok().map(|metadata| metadata.uid()) == self.owner
    }

    /// Not checked: the standard library does not know the owner of a file here.
    #[cfg(not(unix))]
    fn owns(&self, _path: &Path) -> bool {
        self.owner.is_none()
    }

    /// Resolving an upstream needs the fetch refspecs, so Git does that.
    fn may_track(&self, configuration: &Entries, branch: &str) -> bool {
        let prefix = format!("branch.{branch}.");
        self.conditional_remotes
            || configuration
                .iter()
                .chain(&self.configuration)
                .any(|(key, _)| key.starts_with(&prefix))
    }

    fn origin_url(&self, configuration: &Entries, location: &Location) -> Option<Option<String>> {
        let is_origin = |(key, _): &&(String, Option<String>)| key.starts_with("remote.origin.");
        if self.configuration.iter().any(|entry| is_origin(&entry)) {
            return None;
        }
        let mut settings = configuration.iter().filter(is_origin).peekable();
        if settings.peek().is_none() {
            // Git before version 3 also reads remotes from these files.
            let legacy = ["remotes/origin", "branches/origin"]
                .iter()
                .any(|path| exists(&location.common_directory.join(path)));
            return (!legacy).then_some(None);
        }
        let url = settings
            .find(|(key, _)| key == "remote.origin.url")?
            .1
            .as_deref()
            .filter(|url| !url.is_empty())?;
        let url = self.rewrite_url(configuration, url);
        Some(Some(url.trim().to_owned()).filter(|url| !url.is_empty()))
    }

    /// Applies the longest matching `url.<base>.insteadOf`.
    fn rewrite_url(&self, configuration: &Entries, url: &str) -> String {
        let mut longest: Option<(&str, &str)> = None;
        for (key, value) in self.configuration.iter().chain(configuration) {
            let Some(base) = key
                .strip_prefix("url.")
                .and_then(|key| key.strip_suffix(".insteadof"))
            else {
                continue;
            };
            if let Some(prefix) = value.as_deref()
                && url.starts_with(prefix)
                && longest.is_none_or(|(_, longest)| longest.len() < prefix.len())
            {
                longest = Some((base, prefix));
            }
        }
        match longest {
            Some((base, prefix)) => format!("{base}{}", &url[prefix.len()..]),
            None => url.to_owned(),
        }
    }
}

/// Whether `safe.directory` allows all repositories. An empty value resets it.
fn trusts_any_owner(configuration: &Entries) -> bool {
    let mut is_trusted = false;
    for (key, value) in configuration {
        if key == "safe.directory" {
            match value.as_deref() {
                Some("*") => is_trusted = true,
                None | Some("") => is_trusted = false,
                Some(_) => {}
            }
        }
    }
    is_trusted
}

/// Checks that nothing in the repository's own configuration changes how its
/// files must be read, and returns the length of its object ids.
fn supported_format(configuration: &Entries, git_directory: &Path, root: &Path) -> Option<usize> {
    let mut version = "0";
    let mut hash_length = 20;
    for (key, value) in configuration {
        let value = value.as_deref();
        match key.as_str() {
            "core.repositoryformatversion" => {
                version = value.filter(|value| matches!(*value, "0" | "1"))?;
            }
            "core.bare" if value != Some("false") => return None,
            "core.worktree" => {
                // Submodules point back to their checkout like this.
                let worktree = git_directory.join(value?).canonicalize().ok()?;
                if worktree != root.canonicalize().ok()? {
                    return None;
                }
            }
            "extensions.objectformat" => {
                hash_length = match value? {
                    "sha1" => 20,
                    "sha256" => 32,
                    _ => return None,
                };
            }
            "extensions.worktreeconfig"
            | "extensions.partialclone"
            | "extensions.noop"
            | "extensions.preciousobjects" => {}
            _ if key.starts_with("extensions.")
                || key == "include.path"
                || key.starts_with("includeif.") =>
            {
                return None;
            }
            _ => {}
        }
    }
    (version == "1" || hash_length == 20).then_some(hash_length)
}

/// `None` for spellings of a boolean that Git does not write itself.
fn flag(configuration: &Entries, name: &str) -> Option<bool> {
    let value = configuration.iter().rev().find(|(key, _)| key == name);
    match value.map(|(_, value)| value.as_deref()) {
        None | Some(Some("false")) => Some(false),
        Some(Some("true")) => Some(true),
        Some(_) => None,
    }
}

fn is_harmless_include(origin: &str, path: Option<&str>) -> bool {
    let resolve = || {
        let path = path?;
        if let Some(path) = path.strip_prefix("~/") {
            return Some(env::home_dir()?.join(path));
        }
        if path.starts_with(['~', '%']) {
            return None;
        }
        Some(
            Path::new(origin.strip_prefix("file:")?)
                .parent()?
                .join(path),
        )
    };
    let Some(path) = resolve() else {
        return false;
    };
    match fs::read(path) {
        Ok(bytes) => config_file::parse(&bytes).is_some_and(|entries| {
            !entries.iter().any(|(key, _)| {
                ["url.", "remote.", "branch.", "include"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
            })
        }),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// The standard library cannot ask for the user id, but files show it. A wrong
/// guess only means that Git is asked.
#[cfg(unix)]
fn current_user() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self")
        .or_else(|_| fs::metadata(env::home_dir().unwrap_or_default()))
        .ok()
        .map(|metadata| metadata.uid())
}

#[cfg(not(unix))]
fn current_user() -> Option<u32> {
    None
}

enum Loose {
    Missing,
    Symbolic(String),
    Id(String),
}

struct References<'a> {
    location: &'a Location,
    packed: String,
}

impl<'a> References<'a> {
    fn open(location: &'a Location) -> Option<Self> {
        let packed = read_optional(&location.common_directory.join("packed-refs"))?;
        let packed = packed.unwrap_or_default();
        (packed.is_empty() || packed.ends_with('\n')).then_some(Self { location, packed })
    }

    /// The commit, empty before the first one, and the branch unless detached.
    fn head(&self) -> Option<(String, Option<String>)> {
        match self.loose(&self.location.git_directory.join("HEAD"))? {
            Loose::Missing => None,
            Loose::Id(id) => Some((id, None)),
            Loose::Symbolic(name) => {
                let branch = name.strip_prefix("refs/heads/")?;
                let revision = self.resolve(&name)?.unwrap_or_default();
                (!self.is_ambiguous(branch)).then(|| (revision, Some(branch.to_owned())))
            }
        }
    }

    fn origin_branch(&self) -> Option<Option<String>> {
        let origin = "refs/remotes/origin/";
        let head = self
            .location
            .common_directory
            .join("refs/remotes/origin/HEAD");
        match self.loose(&head)? {
            Loose::Symbolic(target) => {
                let branch = target.strip_prefix(origin)?;
                self.resolve(&target)?;
                return (!self.is_ambiguous_origin(branch)).then(|| Some(branch.to_owned()));
            }
            Loose::Id(_) => return None,
            Loose::Missing => {}
        }
        for branch in ["main", "master"] {
            let name = format!("{origin}{branch}");
            // `git for-each-ref` would also list branches below this name.
            if self.location.common_directory.join(&name).is_dir()
                || self.packed.contains(&format!(" {name}/"))
            {
                return None;
            }
            if self.resolve(&name)?.is_some() {
                return (!self.is_ambiguous_origin(branch)).then(|| Some(branch.to_owned()));
            }
        }
        Some(None)
    }

    /// The object id of a reference that may not exist.
    fn resolve(&self, name: &str) -> Option<Option<String>> {
        match self.loose(&self.location.common_directory.join(name))? {
            Loose::Id(id) => Some(Some(id)),
            Loose::Symbolic(_) => None,
            Loose::Missing => {
                let Some(end) = self.packed.find(&format!(" {name}\n")) else {
                    return Some(None);
                };
                let start = self.packed[..end].rfind('\n').map_or(0, |start| start + 1);
                self.object_id(&self.packed[start..end]).map(Some)
            }
        }
    }

    fn loose(&self, path: &Path) -> Option<Loose> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(metadata) if metadata.is_dir() => return Some(Loose::Missing),
            Err(error) if is_missing(&error) => return Some(Loose::Missing),
            // Old versions of Git made symbolic references symbolic links.
            _ => return None,
        }
        let content = fs::read_to_string(path).ok()?;
        let content = content.trim_end_matches('\n');
        if let Some(name) = content.strip_prefix("ref: ") {
            return is_plain_name(name).then(|| Loose::Symbolic(name.to_owned()));
        }
        self.object_id(content).map(Loose::Id)
    }

    fn object_id(&self, text: &str) -> Option<String> {
        let valid = text.len() == self.location.hash_length * 2
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && text.bytes().any(|byte| byte != b'0');
        valid.then(|| text.to_owned())
    }

    /// Whether Git would print more than the short name to keep it unique.
    fn is_ambiguous(&self, short_name: &str) -> bool {
        exists(&self.location.git_directory.join(short_name))
            || ["", "refs/", "refs/tags/"].iter().any(|prefix| {
                let name = format!("{prefix}{short_name}");
                exists(&self.location.common_directory.join(&name))
                    || self.packed.contains(&format!(" {name}\n"))
            })
    }

    fn is_ambiguous_origin(&self, branch: &str) -> bool {
        let short_name = format!("origin/{branch}");
        let local = format!("refs/heads/{short_name}");
        self.is_ambiguous(&short_name)
            || exists(&self.location.common_directory.join(&local))
            || self.packed.contains(&format!(" {local}\n"))
    }
}

/// Stricter than `git check-ref-format`; other names go to the fallback.
fn is_plain_name(name: &str) -> bool {
    name.starts_with("refs/")
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
        })
        && !name.contains("..")
        && !name.contains("@{")
        && !name.contains(|character: char| {
            character.is_whitespace() || character.is_control() || "~^:?*[\\".contains(character)
        })
}

/// The outer `None` is an error other than a missing file.
fn read_optional(path: &Path) -> Option<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Some(Some(content)),
        Err(error) if is_missing(&error) => Some(None),
        Err(_) => None,
    }
}

fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_of_others_are_read_only_if_all_are_allowed() {
        let directory = tempfile::tempdir().unwrap();
        let output = git_command()
            .args(["init", "-q"])
            .arg(directory.path())
            .output();
        assert!(output.unwrap().status.success());
        let environment = |settings: &str| {
            let configuration = config_file::parse(settings.as_bytes()).unwrap();
            Environment {
                any_owner: trusts_any_owner(&configuration),
                configuration,
                conditional_remotes: false,
                owner: Some(u32::MAX - 1),
            }
        };
        let all = "[safe]\ndirectory = /a\ndirectory = *\ndirectory = /b\n";
        assert!(environment(all).read(directory.path()).is_some());
        for settings in ["", "[safe]\ndirectory = *\ndirectory =\n"] {
            assert!(environment(settings).read(directory.path()).is_none());
        }
    }

    #[test]
    fn global_settings_rewrite_remotes() {
        let directory = tempfile::tempdir().unwrap();
        let global = "[url \"ssh://git@a/\"]\ninsteadOf = https://a/\n\
                      [url \"ssh://git@a/team/\"]\ninsteadOf = https://a/t/\n";
        let environment = Environment {
            configuration: config_file::parse(global.as_bytes()).unwrap(),
            conditional_remotes: false,
            owner: None,
            any_owner: false,
        };
        let location = Location {
            git_directory: directory.path().to_path_buf(),
            common_directory: directory.path().to_path_buf(),
            hash_length: 20,
        };
        let origin_url = |url: &str| {
            let text = format!("[remote \"origin\"]\nurl = {url}\n");
            let configuration = config_file::parse(text.as_bytes()).unwrap();
            environment.origin_url(&configuration, &location).unwrap()
        };
        let expected = |url: &str| Some(url.to_owned());
        assert_eq!(origin_url("https://a/b"), expected("ssh://git@a/b"));
        assert_eq!(origin_url("https://a/t/b"), expected("ssh://git@a/team/b"));
        assert_eq!(origin_url("https://c/b"), expected("https://c/b"));
    }

    #[test]
    fn conditional_includes_matter_only_with_remote_settings() {
        let directory = tempfile::tempdir().unwrap();
        let origin = format!("file:{}", directory.path().join("gitconfig").display());
        let write = |name: &str, text: &str| fs::write(directory.path().join(name), text).unwrap();
        write("identity", "[user]\nname = Work\n");
        write("rewrite", "[url \"b\"]\ninsteadOf = a\n");
        write("nested", "[include]\npath = rewrite\n");
        write("damaged", "[user\n");
        for (name, is_harmless) in [
            ("identity", true),
            ("missing", true),
            ("rewrite", false),
            ("nested", false),
            ("damaged", false),
            ("~someone/identity", false),
        ] {
            assert_eq!(
                is_harmless_include(&origin, Some(name)),
                is_harmless,
                "{name}"
            );
        }
        assert!(!is_harmless_include("command line:", Some("identity")));
    }
}
