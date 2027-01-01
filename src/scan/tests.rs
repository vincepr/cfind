//! Every scan here is compared with the implementation that asked the `git`
//! command for everything and searched directories one by one.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ffi::OsStr,
    process::Command,
    time::{Duration, SystemTime},
};

use tempfile::TempDir;
use walkdir::WalkDir;

use super::*;

const PRUNED_DIRECTORIES: [&str; 4] = ["node_modules", "obj", "bin", "target"];

fn reference_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = HashSet::new();
    let mut walk = WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry.unwrap();
        let is_directory = entry.file_type().is_dir();
        if entry.file_name() == OsStr::new(".git") {
            roots.insert(entry.path().parent().unwrap().to_path_buf());
            if is_directory {
                walk.skip_current_dir();
            }
        } else if is_directory
            && PRUNED_DIRECTORIES.contains(&entry.file_name().to_string_lossy().as_ref())
            && entry
                .path()
                .ancestors()
                .skip(1)
                .any(|ancestor| roots.contains(ancestor))
        {
            walk.skip_current_dir();
        }
    }
    if let Some(top) = subprocess::top_level(root)
        && (top.starts_with(root) || root.starts_with(&top))
    {
        roots.insert(top);
    }
    let mut roots = roots.into_iter().collect::<Vec<_>>();
    roots.sort();
    roots
}

/// Without files that only the index has: the old build failed to read them.
fn reference_files(root: &Path) -> Vec<String> {
    let mut files = subprocess::tracked_files(root).unwrap();
    files.retain(|path| {
        SupportedLanguage::from_path(Path::new(path)).is_some() && root.join(path).is_file()
    });
    files.sort();
    files
}

fn assert_matches_git(scan: &Scan, root: &Path) {
    let expected = reference_roots(root)
        .into_par_iter()
        .filter_map(|root| {
            let repository = subprocess::repository(&root).unwrap()?;
            let files = reference_files(&root);
            Some((repository, files))
        })
        .collect::<Vec<_>>();
    assert_eq!(scan.repositories.len(), expected.len());
    for (scanned, (mut repository, files)) in scan.repositories.iter().zip(expected) {
        repository.location = scanned.repository.location.clone();
        assert_eq!(scanned.repository, repository);
        let paths = scanned.files.iter().map(|file| file.path);
        assert!(paths.eq(&files), "files of {}", repository.root.display());
    }
}

struct Workspace {
    _temporary: TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().canonicalize().unwrap().join("workspace");
        fs::create_dir(&root).unwrap();
        Self {
            _temporary: temporary,
            root,
        }
    }

    /// One repository `app` with one commit.
    fn with_repository(files: &[(&str, &str)]) -> Self {
        let workspace = Self::new();
        workspace.repository("app", files);
        workspace
    }

    fn repository(&self, name: &str, files: &[(&str, &str)]) {
        self.git(".", &["init", "-q", "-b", "main", name]);
        for (path, content) in files {
            self.write(&format!("{name}/{path}"), content);
        }
        self.git(name, &["add", "-A"]);
        self.git(name, &["commit", "-q", "--allow-empty", "-m", "first"]);
        self.age_index(name);
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn git(&self, directory: &str, arguments: &[&str]) -> String {
        let output = self.try_git(directory, arguments);
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn try_git(&self, directory: &str, arguments: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(self.root.join(directory))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args([
                "-c",
                "protocol.file.allow=always",
                "-c",
                "core.autocrlf=false",
            ])
            .args(arguments)
            .output()
            .unwrap()
    }

    fn git_path(&self, directory: &str, name: &str) -> PathBuf {
        let path = self.git(directory, &["rev-parse", "--git-path", name]);
        self.root.join(directory).join(path.trim())
    }

    /// As if the index was written long after the files, so that none is racy.
    fn age_index(&self, directory: &str) {
        let index = File::options()
            .write(true)
            .open(self.git_path(directory, "index"))
            .unwrap();
        index
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
    }

    fn scan(&self) -> Scan {
        // All files look settled from the future.
        let started = ScanStart::now().after(Duration::from_secs(3600));
        let scan = scan_from(started, &self.root, &SupportedLanguage::ALL).unwrap();
        assert_matches_git(&scan, &self.root);
        for scanned in &scan.repositories {
            for file in scanned.files.iter() {
                let content = fs::read(scanned.repository.root.join(file.path)).unwrap();
                assert_eq!(file.content, ContentId::of(&content), "{}", file.path);
            }
        }
        scan
    }

    fn native_scan(&self) -> Scan {
        let scan = self.scan();
        assert_eq!(scan.stats.git_fallbacks, 0);
        scan
    }

    /// Scans twice around an edit, returning `kind path` for every change.
    fn changes_after(&self, edit: impl FnOnce(&Self)) -> Vec<String> {
        let before = contents(&self.native_scan());
        edit(self);
        changes(&before, &contents(&self.native_scan()))
    }
}

/// Every file by repository and path.
fn contents(scan: &Scan) -> BTreeMap<(PathBuf, String), ContentId> {
    scan.repositories
        .iter()
        .flat_map(|found| {
            let root = &found.repository.root;
            let files = found.files.iter();
            files.map(move |file| ((root.clone(), file.path.to_owned()), file.content))
        })
        .collect()
}

fn changes(
    before: &BTreeMap<(PathBuf, String), ContentId>,
    after: &BTreeMap<(PathBuf, String), ContentId>,
) -> Vec<String> {
    let files = before.keys().chain(after.keys()).collect::<BTreeSet<_>>();
    files
        .into_iter()
        .filter_map(|file| {
            let kind = match (before.get(file), after.get(file)) {
                (None, _) => "Added",
                (_, None) => "Removed",
                (before, after) if before != after => "Modified",
                _ => return None,
            };
            Some(format!("{kind} {}", file.1))
        })
        .collect()
}

fn paths(scan: &Scan) -> Vec<&str> {
    let files = scan
        .repositories
        .iter()
        .flat_map(|found| found.files.iter());
    files.map(|file| file.path).collect()
}

/// Compares a whole directory of repositories, such as the benchmark corpus:
/// `CFIND_COMPARE=/path cargo test --release compare_directory -- --ignored --nocapture`
#[test]
#[ignore = "needs a directory of repositories in CFIND_COMPARE"]
fn compare_directory() {
    let root = PathBuf::from(std::env::var_os("CFIND_COMPARE").unwrap());
    let root = root.canonicalize().unwrap();
    let scan = scan(&root, &SupportedLanguage::ALL).unwrap();
    assert_matches_git(&scan, &root);
    eprintln!("{:?}", scan.stats);

    // A checkout may convert line endings; anything else would be a wrong id.
    let converted = scan
        .repositories
        .par_iter()
        .flat_map_iter(|found| found.files.iter().map(move |file| (found, file)))
        .filter(|(found, file)| {
            let root = &found.repository.root;
            let content = fs::read(root.join(file.path)).unwrap();
            let id = ContentId::of(&content);
            assert_eq!(id.size, file.content.size);
            if id == file.content {
                return false;
            }
            let blob = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["hash-object", "--", file.path])
                .output()
                .unwrap();
            let blob = String::from_utf8(blob.stdout).unwrap();
            let hash = file.content.hash.map(|byte| format!("{byte:02x}"));
            assert!(blob.starts_with(&hash.concat()), "{root:?} {}", file.path);
            true
        })
        .count();
    eprintln!("{converted} files were converted on checkout");
}

#[test]
fn clean_files_are_identified_without_opening_them() {
    let workspace = Workspace::with_repository(&[
        ("src/lib.rs", "struct A;\n"),
        ("src/empty.rs", ""),
        ("src/notes.txt", "text\n"),
        ("web/App.TSX", "class A {}\n"),
    ]);
    let scan = workspace.native_scan();
    assert_eq!(paths(&scan), ["src/empty.rs", "src/lib.rs", "web/App.TSX"]);
    assert_eq!(scan.stats.files_read, 0);

    let only_rust = super::scan(&workspace.root, &[SupportedLanguage::Rust]).unwrap();
    assert_eq!(paths(&only_rust), ["src/empty.rs", "src/lib.rs"]);
}

#[test]
fn reports_staged_unstaged_deleted_and_renamed_files() {
    let workspace = Workspace::with_repository(&[
        ("deleted.rs", "struct Deleted;\n"),
        ("moved.rs", "struct Moved;\n"),
        ("staged.rs", "struct Staged;\n"),
        ("unstaged.rs", "struct Unstaged;\n"),
        ("untouched.rs", "struct Untouched;\n"),
    ]);
    let changes = workspace.changes_after(|workspace| {
        workspace.write("app/staged.rs", "struct Changed;\n");
        workspace.write("app/new.rs", "struct New;\n");
        workspace.git("app", &["add", "staged.rs", "new.rs"]);
        workspace.git("app", &["mv", "moved.rs", "renamed.rs"]);
        workspace.write("app/unstaged.rs", "struct Changed;\n");
        workspace.write("app/untracked.rs", "struct Untracked;\n");
        fs::remove_file(workspace.root.join("app/deleted.rs")).unwrap();
    });
    assert_eq!(
        changes,
        [
            "Removed deleted.rs",
            "Removed moved.rs",
            "Added new.rs",
            "Added renamed.rs",
            "Modified staged.rs",
            "Modified unstaged.rs",
        ]
    );
}

#[test]
fn touching_a_file_is_not_a_change() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    let changes = workspace.changes_after(|workspace| {
        workspace.write("app/lib.rs", "struct A;\n");
    });
    assert!(changes.is_empty(), "{changes:?}");
}

#[test]
fn notices_same_size_edits_with_a_restored_modification_time() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    let path = workspace.root.join("app/lib.rs");
    let rewrite = |content: &str| {
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        // Let the clock of the file system advance.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&path, content).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(modified).unwrap();
    };
    if cfg!(unix) {
        let changes = workspace.changes_after(|_| rewrite("struct B;\n"));
        assert_eq!(changes, ["Modified lib.rs"]);
    }
}

#[test]
fn reads_files_as_recent_as_the_index() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    let modified = fs::metadata(workspace.root.join("app/lib.rs"))
        .unwrap()
        .modified()
        .unwrap();
    let index = File::options()
        .write(true)
        .open(workspace.root.join("app/.git/index"))
        .unwrap();
    index.set_modified(modified).unwrap();
    assert_eq!(workspace.native_scan().stats.files_read, 1);
}

#[test]
fn reading_reports_the_identity_of_the_bytes_returned() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    let scan = scan(&workspace.root, &SupportedLanguage::ALL).unwrap();
    let scanned = &scan.repositories[0];
    let file = scanned.files.get(0).unwrap();
    workspace.write("app/lib.rs", "struct B;\n");
    let (content, id) = scan.read(&scanned.repository, &file).unwrap();
    assert_eq!(content, b"struct B;\n");
    assert_eq!(id, ContentId::of(b"struct B;\n"));
    assert_ne!(id, file.content);
}

#[test]
fn intent_to_add_files_are_identified_by_their_content() {
    let workspace = Workspace::with_repository(&[]);
    let changes = workspace.changes_after(|workspace| {
        workspace.write("app/filled.rs", "struct Planned;\n");
        workspace.write("app/hollow.rs", "");
        workspace.git("app", &["add", "-N", "filled.rs", "hollow.rs"]);
        workspace.age_index("app");
    });
    assert_eq!(changes, ["Added filled.rs", "Added hollow.rs"]);
}

#[test]
fn leaves_out_conflicted_files() {
    let workspace = Workspace::with_repository(&[
        ("conflict.rs", "struct Base;\n"),
        ("peace.rs", "struct Peace;\n"),
    ]);
    workspace.git("app", &["checkout", "-q", "-b", "other"]);
    workspace.write("app/conflict.rs", "struct Theirs;\n");
    workspace.git("app", &["commit", "-q", "-am", "theirs"]);
    workspace.git("app", &["checkout", "-q", "main"]);
    workspace.write("app/conflict.rs", "struct Ours;\n");
    workspace.git("app", &["commit", "-q", "-am", "ours"]);
    let changes = workspace.changes_after(|workspace| {
        assert!(
            !workspace
                .try_git("app", &["merge", "other"])
                .status
                .success()
        );
    });
    assert_eq!(changes, ["Removed conflict.rs"]);
}

#[test]
fn skip_worktree_files_count_only_while_they_exist() {
    let workspace = Workspace::with_repository(&[
        ("absent.rs", "struct Absent;\n"),
        ("edited.rs", "struct Edited;\n"),
    ]);
    let flag = ["update-index", "--skip-worktree", "absent.rs", "edited.rs"];
    workspace.git("app", &flag);
    workspace.age_index("app");
    let changes = workspace.changes_after(|workspace| {
        workspace.write("app/edited.rs", "struct Hidden;\n");
        fs::remove_file(workspace.root.join("app/absent.rs")).unwrap();
    });
    assert_eq!(changes, ["Removed absent.rs", "Modified edited.rs"]);
}

#[test]
fn assume_unchanged_does_not_hide_an_edit() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    workspace.git("app", &["update-index", "--assume-unchanged", "lib.rs"]);
    workspace.age_index("app");
    let changes = workspace.changes_after(|workspace| {
        workspace.write("app/lib.rs", "struct Edited;\n");
    });
    assert_eq!(changes, ["Modified lib.rs"]);
}

#[test]
fn reads_sparse_checkouts() {
    let workspace = Workspace::with_repository(&[
        ("inside/a.rs", "struct A;\n"),
        ("outside/deep/b.rs", "struct B;\n"),
        ("root.rs", "struct Root;\n"),
    ]);
    workspace.git(
        "app",
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--sparse-index",
            "inside",
        ],
    );
    workspace.age_index("app");
    let scan = workspace.native_scan();
    assert_eq!(paths(&scan), ["inside/a.rs", "root.rs"]);

    // Git treats a directory that came back as part of the checkout.
    workspace.write("app/outside/deep/b.rs", "struct B;\n");
    let scan = workspace.scan();
    assert_eq!(
        paths(&scan),
        ["inside/a.rs", "outside/deep/b.rs", "root.rs"]
    );
    assert_eq!(scan.stats.git_fallbacks, 1);
}

#[test]
fn follows_branch_switches() {
    let workspace = Workspace::with_repository(&[
        ("common.rs", "struct Common;\n"),
        ("main.rs", "struct Main;\n"),
    ]);
    workspace.git("app", &["checkout", "-q", "-b", "feature/x"]);
    workspace.git("app", &["rm", "-q", "main.rs"]);
    workspace.write("app/feature.rs", "struct Feature;\n");
    workspace.git("app", &["add", "-A"]);
    workspace.git("app", &["commit", "-q", "-m", "feature"]);
    workspace.git("app", &["checkout", "-q", "main"]);
    let changes = workspace.changes_after(|workspace| {
        workspace.git("app", &["checkout", "-q", "feature/x"]);
    });
    assert_eq!(changes, ["Added feature.rs", "Removed main.rs"]);

    workspace.git("app", &["checkout", "-q", "--detach"]);
    let scan = workspace.native_scan();
    assert_eq!(scan.repositories[0].repository.current_branch, None);
}

#[test]
fn reads_repositories_without_commits_or_index() {
    let workspace = Workspace::new();
    workspace.git(".", &["init", "-q", "-b", "trunk", "empty"]);
    workspace.git(".", &["init", "-q", "-b", "main", "staged"]);
    workspace.write("staged/lib.rs", "struct A;\n");
    workspace.git("staged", &["add", "."]);
    let scan = workspace.native_scan();
    assert_eq!(paths(&scan), ["lib.rs"]);
    let empty = &scan.repositories[0].repository;
    assert_eq!(empty.revision, "");
    assert_eq!(empty.branch.as_deref(), Some("trunk"));
}

#[test]
fn searches_build_directories_only_outside_of_repositories() {
    let workspace = Workspace::with_repository(&[
        ("src/deep/a.rs", "struct A;\n"),
        ("bin/tool.rs", "struct Tool;\n"),
    ]);
    let source = [("lib.rs", "struct Nested;\n")];
    workspace.repository("app/src/deep/nested", &source);
    workspace.repository("app/bin/pruned", &source);
    workspace.repository("app/.cache/obj/searched", &source);
    workspace.repository("plain/node_modules/found", &source);
    assert_eq!(workspace.native_scan().repositories.len(), 4);

    // Becoming a repository hides the build directories below.
    workspace.git(".", &["init", "-q", "plain"]);
    let roots = workspace.native_scan().repositories.into_iter();
    let mut roots = roots.map(|scanned| scanned.repository.root);
    assert_eq!(roots.next_back(), Some(workspace.root.join("plain")));
}

#[test]
fn reads_linked_worktrees_and_submodules() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    workspace.git(
        "app",
        &["worktree", "add", "-q", "-b", "topic", "../linked"],
    );
    workspace.write("linked/topic.rs", "struct Topic;\n");
    workspace.git("linked", &["add", "."]);
    workspace.write("app/.git/FETCH_HEAD", "");
    let library = workspace.root.join("app");
    workspace.repository("outer", &[("outer.rs", "struct Outer;\n")]);
    let add = [
        "submodule",
        "add",
        "-q",
        library.to_str().unwrap(),
        "module.rs",
    ];
    workspace.git("outer", &add);
    let scan = workspace.native_scan();
    let roots = scan
        .repositories
        .iter()
        .map(|scanned| {
            scanned
                .repository
                .root
                .strip_prefix(&workspace.root)
                .unwrap()
        })
        .collect::<Vec<_>>();
    let expected = ["app", "linked", "outer", "outer/module.rs"];
    assert_eq!(roots, expected.map(Path::new));
    let current = scan.repositories[1].repository.current_branch.as_deref();
    assert_eq!(current, Some("topic"));
    assert_eq!(scan.repositories[1].repository.last_fetch_at, None);
}

#[test]
fn searching_below_a_repository_includes_it() {
    let workspace =
        Workspace::with_repository(&[("lib.rs", "struct A;\n"), ("src/inner/b.rs", "struct B;\n")]);
    let inner = workspace.root.join("app/src/inner");
    let scan = scan(&inner, &SupportedLanguage::ALL).unwrap();
    assert_matches_git(&scan, &inner);
    assert_eq!(paths(&scan), ["lib.rs", "src/inner/b.rs"]);
}

#[test]
fn asks_git_about_stray_markers() {
    let workspace = Workspace::with_repository(&[("sub/lib.rs", "struct A;\n")]);
    workspace.write("stray/.git", "not a pointer\n");
    workspace.write("empty/.git/nothing", "");
    // Git ignores this marker and finds the repository around it.
    workspace.write("app/sub/.git/nothing", "");
    let scan = workspace.scan();
    assert_eq!(paths(&scan), ["sub/lib.rs", "lib.rs"]);
    assert_eq!(scan.stats.git_fallbacks, 3);
}

#[test]
fn reads_all_index_versions() {
    let long = format!("{}/long.rs", ["directory"; 450].join("/"));
    let files = ["a.rs", "ab.rs", "b/c.rs", "b/cd/e.rs", "later.rs", "z.rs"];
    for version in ["2", "3", "4"] {
        let workspace = Workspace::with_repository(&files.map(|path| (path, path)));
        // Longer than the length field, and too deep for most file systems.
        let blob = workspace.git("app", &["hash-object", "-w", "a.rs"]);
        let entry = format!("100644,{},{long}", blob.trim());
        workspace.git("app", &["update-index", "--add", "--cacheinfo", &entry]);
        if version != "2" {
            // Version 3 is only written when an entry needs it.
            workspace.git("app", &["rm", "-q", "--cached", "later.rs"]);
            workspace.git("app", &["add", "-N", "later.rs"]);
            workspace.git("app", &["update-index", "--index-version", version]);
        }
        workspace.age_index("app");
        let index = fs::read(workspace.root.join("app/.git/index")).unwrap();
        assert_eq!(index[7].to_string(), version);
        assert_eq!(paths(&workspace.native_scan()), files);

        let mut found_long = false;
        index_file::for_each_entry(&index, 20, |entry| {
            found_long |= entry.path == long.as_bytes();
        })
        .unwrap();
        assert!(found_long);
    }
}

#[test]
fn reads_sha256_repositories() {
    let workspace = Workspace::new();
    workspace.git(".", &["init", "-q", "--object-format=sha256", "app"]);
    workspace.write("app/lib.rs", "struct A;\n");
    workspace.write("app/empty.rs", "");
    workspace.git("app", &["add", "."]);
    workspace.git("app", &["commit", "-q", "-m", "first"]);
    workspace.age_index("app");
    let scan = scan(&workspace.root, &SupportedLanguage::ALL).unwrap();
    assert_matches_git(&scan, &workspace.root);
    assert_eq!(scan.stats.git_fallbacks, 0);
    assert_eq!(scan.stats.files_read, 0);
    assert_eq!(scan.repositories[0].repository.revision.len(), 64);
    let blob = workspace.git("app", &["rev-parse", "HEAD:lib.rs"]);
    let hash = scan.repositories[0].files.get(1).unwrap().content.hash;
    assert!(blob.starts_with(&hash.map(|byte| format!("{byte:02x}")).concat()));
}

#[test]
fn leaves_split_indexes_and_reftables_to_git() {
    let workspace = Workspace::with_repository(&[("lib.rs", "struct A;\n")]);
    workspace.git("app", &["update-index", "--split-index"]);
    workspace.write("app/more.rs", "struct More;\n");
    workspace.git("app", &["add", "."]);
    let mut expected = 1;
    let init = ["init", "-q", "--ref-format=reftable", "tables"];
    // Older versions of Git do not know the format.
    if workspace.try_git(".", &init).status.success() {
        workspace.write("tables/table.rs", "struct Table;\n");
        workspace.git("tables", &["add", "."]);
        workspace.git("tables", &["commit", "-q", "-m", "first"]);
        expected += 1;
    }
    let before = workspace.scan();
    assert_eq!(before.stats.git_fallbacks, expected);
}

#[test]
fn damaged_indexes_never_panic() {
    let workspace = Workspace::with_repository(&[
        ("a.rs", "struct A;\n"),
        ("directory/b.rs", "struct B;\n"),
        ("directory/c.rs", "struct C;\n"),
    ]);
    let path = workspace.root.join("app/.git/index");
    for version in ["2", "4"] {
        workspace.git("app", &["update-index", "--index-version", version]);
        let index = fs::read(&path).unwrap();
        for length in 0..index.len() {
            let parsed = index_file::for_each_entry(&index[..length], 20, |_| {});
            // Cutting exactly before the optional tree extension is undetectable.
            assert!(parsed.is_none() || length > index.len() / 2, "{length}");
        }
        for position in 0..index.len() {
            for value in [0, 1, 0x7f, 0x80, 0xff] {
                let mut damaged = index.clone();
                damaged[position] = value;
                let _ = index_file::for_each_entry(&damaged, 20, |_| {});
            }
        }
        // Git itself decides what to make of such a file.
        fs::write(&path, &index[..90]).unwrap();
        let result = scan(&workspace.root, &SupportedLanguage::ALL);
        assert!(result.is_err() || result.unwrap().stats.git_fallbacks == 1);
        fs::write(&path, &index).unwrap();
    }
}

#[test]
fn reads_unusual_paths() {
    let mut files = vec![
        "with space.rs",
        "-dash.rs",
        "\u{e4}\u{f6}.rs",
        ".hidden/.a.rs",
    ];
    if cfg!(unix) {
        files.extend(["quote\".rs", "tab\tnew\nline.rs", "back\\slash.rs"]);
    }
    let workspace =
        Workspace::with_repository(&files.iter().map(|path| (*path, *path)).collect::<Vec<_>>());
    let scan = workspace.native_scan();
    let found = paths(&scan).into_iter().collect::<BTreeSet<_>>();
    assert_eq!(found, files.into_iter().collect());
}

#[cfg(target_os = "linux")]
#[test]
fn rejects_source_paths_that_are_not_unicode() {
    use std::os::unix::ffi::OsStrExt;
    let workspace = Workspace::with_repository(&[("a.rs", "struct A;\n")]);
    let app = workspace.root.join("app");
    fs::write(app.join(OsStr::from_bytes(b"image-\xff.png")), "").unwrap();
    workspace.git("app", &["add", "."]);
    assert_eq!(paths(&workspace.native_scan()), ["a.rs"]);

    fs::write(app.join(OsStr::from_bytes(b"source-\xff.rs")), "").unwrap();
    workspace.git("app", &["add", "."]);
    let error = scan(&workspace.root, &SupportedLanguage::ALL).unwrap_err();
    assert!(format!("{error:#}").contains("tracked source path is not valid UTF-8"));
    assert!(subprocess::tracked_files(&app).is_err());
}

#[cfg(unix)]
#[test]
fn identifies_symbolic_links_by_the_content_behind_them() {
    use std::os::unix::fs::symlink;
    let workspace = Workspace::with_repository(&[("target.txt", "struct A;\n")]);
    let app = workspace.root.join("app");
    symlink("target.txt", app.join("link.rs")).unwrap();
    symlink("missing", app.join("dangling.rs")).unwrap();
    symlink(".", app.join("directory.rs")).unwrap();
    workspace.git("app", &["add", "."]);
    workspace.age_index("app");
    let changes = workspace.changes_after(|workspace| {
        workspace.write("app/target.txt", "struct B;\n");
    });
    assert_eq!(changes, ["Modified link.rs"]);
}

#[test]
fn reads_remotes_and_branches_like_git() {
    let workspace = Workspace::with_repository(&[("a.rs", "struct A;\n")]);
    let native = |steps: &[&[&str]]| {
        for step in steps {
            workspace.git("app", step);
        }
        workspace.native_scan().repositories.remove(0).repository
    };
    let head = workspace.git("app", &["rev-parse", "HEAD"]);
    let head = head.trim();
    let url = "https://github.com/acme/app.git";

    let repository = native(&[&["remote", "add", "origin", url]]);
    assert_eq!(repository.remote.as_deref(), Some(url));
    assert_eq!(repository.origin_branch, None);

    let repository = native(&[&["update-ref", "refs/remotes/origin/master", head]]);
    assert_eq!(repository.origin_branch.as_deref(), Some("master"));
    let repository = native(&[&["update-ref", "refs/remotes/origin/main", head]]);
    assert_eq!(repository.origin_branch.as_deref(), Some("main"));
    let develop = "refs/remotes/origin/team/develop";
    let repository = native(&[
        &["update-ref", develop, head],
        &["symbolic-ref", "refs/remotes/origin/HEAD", develop],
        &["pack-refs", "--all"],
    ]);
    assert_eq!(repository.origin_branch.as_deref(), Some("team/develop"));
    assert_eq!(repository.revision, head);
    assert!(repository.last_fetch_at.is_some());

    let repository = native(&[&[
        "config",
        "url.git@github.com:.insteadOf",
        "https://github.com/",
    ]]);
    let rewritten = Some("git@github.com:acme/app.git");
    assert_eq!(repository.remote.as_deref(), rewritten);
    native(&[&["config", "extensions.worktreeConfig", "true"]]);
    native(&[&["config", "--worktree", "core.sparseCheckout", "false"]]);

    // From here on, Git prints something that needs its own rules.
    for (step, is_native) in [
        (vec!["config", "--add", "remote.origin.url", "second"], true),
        (vec!["tag", "main"], false),
        (vec!["tag", "-d", "main"], true),
        (vec!["branch", "origin/team/develop"], false),
        (vec!["pack-refs", "--all"], false),
        (vec!["branch", "-D", "origin/team/develop"], true),
        (vec!["config", "include.path", "missing"], false),
        (vec!["config", "--unset", "include.path"], true),
        (vec!["config", "--unset-all", "remote.origin.url"], false),
        (vec!["config", "--remove-section", "remote.origin"], true),
    ] {
        workspace.git("app", &step);
        let scan = workspace.scan();
        assert_eq!(scan.stats.git_fallbacks == 0, is_native, "{step:?}");
    }
}

#[test]
fn asks_git_for_upstream_branches() {
    let workspace = Workspace::with_repository(&[("a.rs", "struct A;\n")]);
    let origin = workspace.root.join("app");
    workspace.git("app", &["branch", "release"]);
    workspace.git("app", &["branch", "topic"]);
    let clone = [
        "clone",
        "-q",
        "-b",
        "release",
        origin.to_str().unwrap(),
        "clone",
    ];
    workspace.git(".", &clone);
    workspace.git("clone", &["remote", "set-head", "origin", "--delete"]);
    workspace.git("clone", &["branch", "-d", "-r", "origin/main"]);
    workspace.git("clone", &["checkout", "-q", "-b", "mine", "origin/topic"]);
    let scan = workspace.native_scan();
    let repository = &scan.repositories[1].repository;
    assert_eq!(repository.branch.as_deref(), Some("topic"));
    assert_eq!(repository.current_branch.as_deref(), Some("mine"));
}
