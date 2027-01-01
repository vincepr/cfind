//! Finds repositories below a root, in parallel.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use rayon::prelude::*;

/// Build output and dependency directories hold no repositories worth
/// indexing, and descending into them dominates discovery time.
const PRUNED_DIRECTORIES: [&str; 4] = ["node_modules", "obj", "bin", "target"];

struct Pending {
    path: PathBuf,
    /// Inside of a repository, build directories are not searched.
    inside_repository: bool,
}

struct Visited {
    is_repository: bool,
    children: Vec<Pending>,
}

/// Repository roots at or below `root`, in no particular order.
pub(crate) fn discover(root: &Path) -> Result<Vec<PathBuf>> {
    let mut repositories = Vec::new();
    let mut level = vec![Pending {
        path: root.to_path_buf(),
        inside_repository: false,
    }];
    while !level.is_empty() {
        let visited = level
            .par_iter()
            .with_min_len(16)
            .map(|directory| {
                visit(directory, directory.path == root)
                    .with_context(|| format!("could not list {}", directory.path.display()))
                    .with_context(|| {
                        format!("could not inspect repositories under {}", root.display())
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut next = Vec::with_capacity(visited.iter().map(|visit| visit.children.len()).sum());
        for (directory, visit) in level.into_iter().zip(visited) {
            if visit.is_repository {
                repositories.push(directory.path);
            }
            next.extend(visit.children);
        }
        level = next;
    }
    Ok(repositories)
}

fn visit(directory: &Pending, is_root: bool) -> io::Result<Visited> {
    let mut is_repository = false;
    let mut names = Vec::new();
    match fs::read_dir(&directory.path) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                if name == ".git" {
                    is_repository = true;
                } else if entry.file_type()?.is_dir() {
                    names.push(name);
                }
            }
        }
        // Deleted after its parent was listed.
        Err(error) if error.kind() == io::ErrorKind::NotFound && !is_root => {}
        Err(error) => return Err(error),
    }
    let children = names
        .into_iter()
        .filter_map(|name| {
            // Names sorting before `.git`, such as `.cache`, have always been
            // searched completely.
            let inside_repository = directory.inside_repository
                || (is_repository && name.as_os_str() > OsStr::new(".git"));
            let is_build_output = PRUNED_DIRECTORIES.iter().any(|pruned| name == *pruned);
            (!(inside_repository && is_build_output)).then(|| Pending {
                path: directory.path.join(&name),
                inside_repository,
            })
        })
        .collect();
    Ok(Visited {
        is_repository,
        children,
    })
}
