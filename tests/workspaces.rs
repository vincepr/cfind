use std::{collections::HashSet, fs, path::Path, process::Command, time::Duration};

use cfind::{
    config::{Config, SupportedLanguage},
    index::{Index, rebuild},
    search::search,
};
use tempfile::TempDir;

#[test]
fn workspaces_have_independent_indexes_and_ignore_untracked_files() {
    let temporary = TempDir::new().unwrap();
    let rust_workspace = temporary.path().join("rust-projects");
    let csharp_workspace = temporary.path().join("csharp-projects");
    create_repository(
        &rust_workspace,
        "src/lib.rs",
        "pub struct DatabaseContext;\n",
    );
    create_repository(
        &csharp_workspace,
        "Context.cs",
        "public record MarketplaceContext(int Id);\n",
    );
    fs::write(
        rust_workspace.join("src/untracked.rs"),
        "pub struct MustNotBeIndexed;\n",
    )
    .unwrap();

    let rust_config = config(&rust_workspace, SupportedLanguage::Rust);
    let csharp_config = config(&csharp_workspace, SupportedLanguage::CSharp);
    rebuild(&rust_config).unwrap();
    rebuild(&csharp_config).unwrap();

    assert_ne!(rust_config.index_path, csharp_config.index_path);
    let rust_index = Index::open(&rust_config.index_path).unwrap();
    let rust_results = search(&rust_index, "DatabaseContext", &rust_workspace, 10).unwrap();
    assert_eq!(rust_results.len(), 1);
    assert_eq!(rust_results[0].name, "DatabaseContext");
    assert!(
        search(&rust_index, "MustNotBeIndexed", &rust_workspace, 10)
            .unwrap()
            .iter()
            .all(|result| result.name != "MustNotBeIndexed")
    );

    let csharp_index = Index::open(&csharp_config.index_path).unwrap();
    assert!(
        search(&csharp_index, "DatabaseContext", &csharp_workspace, 10)
            .unwrap()
            .iter()
            .all(|result| result.name != "DatabaseContext")
    );
    let csharp_results =
        search(&csharp_index, "MarketplaceContext", &csharp_workspace, 10).unwrap();
    assert_eq!(csharp_results[0].name, "MarketplaceContext");
    assert_eq!(csharp_results[0].kind, "class");
}

#[test]
fn ignores_malformed_git_markers_without_excluding_cache_repositories() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    let cached_repository = workspace.join(".cache/projects/example");
    create_repository(
        &cached_repository,
        "src/lib.rs",
        "pub struct CachedRepositorySymbol;\n",
    );
    let malformed_candidate = workspace.join(".cache/uv/sdists-v9");
    fs::create_dir_all(&malformed_candidate).unwrap();
    fs::write(
        malformed_candidate.join(".git"),
        "not a valid gitdir pointer\n",
    )
    .unwrap();

    let config = config(&workspace, SupportedLanguage::Rust);
    rebuild(&config).unwrap();

    let index = Index::open(&config.index_path).unwrap();
    let results = search(&index, "CachedRepositorySymbol", &workspace, 10).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].name, "CachedRepositorySymbol");
}

#[test]
fn dependency_directories_are_pruned_only_inside_repositories() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    create_repository(&workspace, "src/lib.rs", "pub struct RootSymbol;\n");
    create_repository(
        &workspace.join("node_modules/vendored"),
        "src/lib.rs",
        "pub struct VendoredSymbol;\n",
    );
    create_repository(
        &temporary.path().join("node_modules/standalone"),
        "src/lib.rs",
        "pub struct StandaloneSymbol;\n",
    );

    let workspace_config = config(&workspace, SupportedLanguage::Rust);
    let standalone_config = config(
        &temporary.path().join("node_modules"),
        SupportedLanguage::Rust,
    );
    rebuild(&workspace_config).unwrap();
    rebuild(&standalone_config).unwrap();

    let index = Index::open(&workspace_config.index_path).unwrap();
    assert_eq!(
        search(&index, "RootSymbol", &workspace, 10).unwrap().len(),
        1
    );
    assert!(
        search(&index, "VendoredSymbol", &workspace, 10)
            .unwrap()
            .iter()
            .all(|result| result.name != "VendoredSymbol")
    );

    // A `node_modules` that is not inside a repository is still searched.
    let standalone_index = Index::open(&standalone_config.index_path).unwrap();
    assert_eq!(
        search(&standalone_index, "StandaloneSymbol", temporary.path(), 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn reindexes_uncommitted_changes_to_tracked_files() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    create_repository(&workspace, "src/lib.rs", "pub struct OriginalContext;\n");
    let config = config(&workspace, SupportedLanguage::Rust);
    rebuild(&config).unwrap();

    fs::write(workspace.join("src/lib.rs"), "pub struct UpdatedContext;\n").unwrap();
    let stats = rebuild(&config).unwrap();
    assert_eq!(stats.parsed_files, 1);

    let index = Index::open(&config.index_path).unwrap();
    assert!(
        search(&index, "OriginalContext", &workspace, 10)
            .unwrap()
            .iter()
            .all(|result| result.name != "OriginalContext")
    );
    assert_eq!(
        search(&index, "UpdatedContext", &workspace, 10).unwrap()[0].name,
        "UpdatedContext"
    );
}

#[test]
fn rebuild_parses_only_changed_files() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    create_repository(
        &workspace,
        "Context.cs",
        "namespace Acme.Data;\npublic class DatabaseContext {}\n",
    );
    let config = config(&workspace, SupportedLanguage::CSharp);
    assert_eq!(rebuild(&config).unwrap().parsed_files, 1);

    let stats = rebuild(&config).unwrap();
    assert_eq!((stats.tracked_source_files, stats.parsed_files), (1, 0));
    assert_eq!(stats.symbols, 2);

    fs::write(
        workspace.join("Added.cs"),
        "namespace Acme.Data;\npublic class AddedContext {}\n",
    )
    .unwrap();
    run_git(&workspace, &["add", "Added.cs"]);
    assert_eq!(rebuild(&config).unwrap().parsed_files, 1);

    let index = Index::open(&config.index_path).unwrap();
    for name in ["DatabaseContext", "AddedContext"] {
        let results = search(&index, name, &workspace, 10).unwrap();
        assert_eq!(results[0].name, name);
        assert_eq!(results[0].namespace.as_deref(), Some("Acme.Data"));
        assert_eq!(results[0].start_line, 2);
    }
}

#[test]
fn identical_files_are_parsed_once() {
    let source = "export class SharedWidget {}\n";
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    let paths = ["one/a.ts", "one/b.ts", "one/c.tsx", "two/a.ts"];
    create_repository(&workspace.join("one"), "a.ts", source);
    create_repository(&workspace.join("two"), "a.ts", source);
    for path in &paths[1..3] {
        fs::write(workspace.join(path), source).unwrap();
    }
    run_git(&workspace.join("one"), &["add", "."]);
    // Files younger than this could still change without a new timestamp.
    std::thread::sleep(Duration::from_millis(2100));

    let config = config(&workspace, SupportedLanguage::TypeScript);
    let stats = rebuild(&config).unwrap();
    // The extension selects the grammar, so the contents alone are not enough.
    assert_eq!((stats.tracked_source_files, stats.parsed_files), (4, 2));
    assert_eq!(stats.symbols, 4);
    let found = || {
        let index = Index::open(&config.index_path).unwrap();
        let results = search(&index, "SharedWidget", &workspace, 10).unwrap();
        let root = workspace.canonicalize().unwrap();
        let mut found = results
            .iter()
            .filter(|result| result.name == "SharedWidget")
            .map(|result| result.local_path.canonicalize().unwrap())
            .map(|path| path.strip_prefix(&root).unwrap().to_owned())
            .collect::<Vec<_>>();
        found.sort();
        found
    };
    assert_eq!(found(), paths.map(Path::new));

    // A copy that changes is no longer one.
    fs::write(workspace.join("one/b.ts"), "export class Other {}\n").unwrap();
    assert_eq!(rebuild(&config).unwrap().parsed_files, 1);
    assert_eq!(
        found(),
        ["one/a.ts", "one/c.tsx", "two/a.ts"].map(Path::new)
    );
}

#[test]
fn minified_files_are_left_out_and_do_not_make_the_index_stale() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    create_repository(root, "web/app.js", "function readable() {}");
    create_repository(root, "named/lib.min.js", "function named() {}");
    let minified = "function minified(a){return a}".repeat(400);
    create_repository(root, "bundled/lib.js", &minified);
    let config = config(root, SupportedLanguage::JavaScript);

    let stats = rebuild(&config).unwrap();
    assert_eq!((stats.tracked_source_files, stats.symbols), (2, 1));
    assert_eq!(rebuild(&config).unwrap().parsed_files, 0);
}

#[test]
fn repositories_without_sources_do_not_mix_up_the_others() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    create_repository(
        &workspace.join("middle"),
        "src/lib.rs",
        "pub struct SturdySymbol;\n",
    );
    let config = config(&workspace, SupportedLanguage::Rust);
    rebuild(&config).unwrap();

    create_repository(&workspace.join("first"), "README.txt", "no source");
    let check = |repositories: usize| {
        let stats = rebuild(&config).unwrap();
        assert_eq!((stats.repositories, stats.parsed_files), (repositories, 0));
        let index = Index::open(&config.index_path).unwrap();
        assert_eq!(index.repositories().len(), repositories);
        let results = search(&index, "SturdySymbol", &workspace, 10).unwrap();
        let expected = workspace.canonicalize().unwrap().join("middle/src/lib.rs");
        assert_eq!(results[0].local_path.canonicalize().unwrap(), expected);
    };
    check(2);
    fs::remove_dir_all(workspace.join("first")).unwrap();
    check(1);
}

fn config(root: &Path, language: SupportedLanguage) -> Config {
    Config {
        root: root.to_path_buf(),
        index_path: root.join(".cfind.sqlite3"),
        languages: HashSet::from([language]),
        stale_after: Duration::from_secs(6 * 60 * 60),
    }
}

fn create_repository(root: &Path, relative_path: &str, source: &str) {
    fs::create_dir_all(root.join(Path::new(relative_path).parent().unwrap())).unwrap();
    run_git(root.parent().unwrap(), &["init", root.to_str().unwrap()]);
    fs::write(root.join(relative_path), source).unwrap();
    run_git(root, &["add", relative_path]);
    run_git(
        root,
        &[
            "-c",
            "user.name=Cfind Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "fixture",
        ],
    );
}

fn run_git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}
