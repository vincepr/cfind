//! Answers the questions of this crate with the `git` command. Slow, but right
//! for every repository layout Git supports, which also makes it the reference
//! that the native reader is tested against.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};

use super::{Repository, git_path, modified_seconds};

/// `None` for a `.git` entry that does not belong to a repository.
pub(crate) fn repository(root: &Path) -> Result<Option<Repository>> {
    let revision = match git_output(root, &["rev-parse", "--verify", "HEAD"]) {
        Ok(revision) => revision.trim().to_owned(),
        Err(_) if git_output(root, &["symbolic-ref", "-q", "HEAD"]).is_ok() => {
            // A repository can have an index and staged files before its
            // first commit. There is no revision for remote links yet.
            String::new()
        }
        Err(error) => {
            // Ignore stray .git markers, but preserve the HEAD error for
            // repositories whose Git directory is otherwise valid.
            if git_output(root, &["rev-parse", "--git-dir"]).is_err() {
                return Ok(None);
            }
            return Err(error)
                .with_context(|| format!("could not read HEAD for {}", root.display()));
        }
    };
    let origin_branch = origin_branch(root);
    let tracked_branch = origin_branch
        .is_none()
        .then(|| tracked_branch(root))
        .flatten();
    let current_branch = current_branch_name(root);
    Ok(Some(Repository {
        root: root.to_path_buf(),
        remote: origin_url(root),
        revision,
        branch: origin_branch
            .clone()
            .or(tracked_branch)
            .or_else(|| current_branch.clone()),
        origin_branch,
        current_branch,
        last_fetch_at: last_fetch_at(root),
        location: None,
    }))
}

/// The worktree that contains a directory.
pub(crate) fn top_level(directory: &Path) -> Option<PathBuf> {
    git_output(directory, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|top| PathBuf::from(top.trim()))
}

pub(crate) fn origin_url(repository: &Path) -> Option<String> {
    git_output(repository, &["remote", "get-url", "origin"])
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn origin_branch(repository: &Path) -> Option<String> {
    let origin_head = git_output(
        repository,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|branch| branch.trim().strip_prefix("origin/").map(str::to_owned));
    if origin_head.is_some() {
        return origin_head;
    }

    git_output(
        repository,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/remotes/origin/main",
            "refs/remotes/origin/master",
        ],
    )
    .ok()
    .and_then(|branches| {
        branches
            .lines()
            .next()
            .and_then(|branch| branch.strip_prefix("origin/"))
            .map(str::to_owned)
    })
}

pub(crate) fn tracked_branch(repository: &Path) -> Option<String> {
    git_output(
        repository,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
    .ok()
    .and_then(|branch| branch.trim().strip_prefix("origin/").map(str::to_owned))
}

fn current_branch_name(repository: &Path) -> Option<String> {
    git_output(repository, &["symbolic-ref", "--short", "HEAD"])
        .ok()
        .map(|branch| branch.trim().to_owned())
        .filter(|branch| !branch.is_empty())
}

fn last_fetch_at(repository: &Path) -> Option<u64> {
    git_metadata_time(repository, "FETCH_HEAD")
        // A clone creates the cached origin refs without creating FETCH_HEAD.
        // origin/HEAD's timestamp is therefore the best local clone-time
        // fallback until the first explicit fetch.
        .or_else(|| git_metadata_time(repository, "refs/remotes/origin/HEAD"))
}

fn git_metadata_time(repository: &Path, git_path: &str) -> Option<u64> {
    let path = git_output(repository, &["rev-parse", "--git-path", git_path]).ok()?;
    modified_seconds(&repository.join(path.trim()))
}

/// Paths of all merged entries whose file was not deleted from the worktree.
pub(crate) fn tracked_files(repository: &Path) -> Result<Vec<String>> {
    let deleted = git_output_bytes(repository, &["ls-files", "--deleted", "-z"])?;
    let deleted_paths = deleted
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| git_path(path, repository))
        .filter_map(Result::transpose)
        .collect::<Result<HashSet<_>>>()?;
    let output = git_output_bytes(repository, &["ls-files", "-s", "-z"])?;
    let mut files = Vec::new();
    for entry in output
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(separator) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let metadata = std::str::from_utf8(&entry[..separator])
            .context("git ls-files returned non-UTF-8 metadata")?;
        let Some(path) = git_path(&entry[separator + 1..], repository)? else {
            continue;
        };
        let mut fields = metadata.split_whitespace();
        let _mode = fields.next();
        let Some(_blob_id) = fields.next() else {
            continue;
        };
        let stage = fields.next().unwrap_or("0");
        if stage == "0" && !deleted_paths.contains(path) {
            files.push(path.to_owned());
        }
    }
    Ok(files)
}

fn git_output(repository: &Path, args: &[&str]) -> Result<String> {
    String::from_utf8(git_output_bytes(repository, args)?).context("Git returned non-UTF-8 output")
}

fn git_output_bytes(repository: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(args)
        .output()
        .with_context(|| format!("could not execute git in {}", repository.display()))?;
    if !output.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}
