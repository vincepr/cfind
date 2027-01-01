pub(crate) mod config_file;
pub(crate) mod index_file;
pub(crate) mod native;
pub(crate) mod subprocess;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::UNIX_EPOCH,
};

use anyhow::{Result, bail};

use crate::config::SupportedLanguage;

/// Tests must not depend on the configuration of whoever runs them.
pub(crate) fn git_command() -> Command {
    #[cfg_attr(not(test), expect(unused_mut))]
    let mut command = Command::new("git");
    #[cfg(test)]
    command.env("GIT_CONFIG_NOSYSTEM", "1").env(
        "GIT_CONFIG_GLOBAL",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
    );
    command
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub root: PathBuf,
    pub remote: Option<String>,
    pub revision: String,
    pub branch: Option<String>,
    pub origin_branch: Option<String>,
    pub current_branch: Option<String>,
    pub last_fetch_at: Option<u64>,
    /// Set when the Git data can be read without the `git` command.
    pub(crate) location: Option<native::Location>,
}

fn modified_seconds(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// `None` for an unreadable name of a file that would not be indexed anyway.
pub(crate) fn git_path<'a>(path: &'a [u8], repository: &Path) -> Result<Option<&'a str>> {
    match std::str::from_utf8(path) {
        Ok(path) => Ok(Some(path)),
        Err(_) if has_supported_source_extension(path) => bail!(
            "tracked source path is not valid UTF-8 in {}; cfind cannot index it",
            repository.display()
        ),
        Err(_) => Ok(None),
    }
}

fn has_supported_source_extension(path: &[u8]) -> bool {
    let extension = path.rsplit(|byte| *byte == b'.').next().unwrap_or_default();
    std::str::from_utf8(extension)
        .ok()
        .and_then(SupportedLanguage::from_extension)
        .is_some()
}

pub fn remote_file_url(
    remote: Option<&str>,
    revision: &str,
    relative_path: &str,
    start_line: usize,
    end_line: usize,
) -> Option<String> {
    remote_url(
        remote,
        revision,
        relative_path,
        Some((start_line, end_line)),
    )
}

/// Anchors the declaration line only; a range would highlight whole generated
/// files, whose types span thousands of lines.
pub fn remote_branch_file_url(
    remote: Option<&str>,
    branch: &str,
    relative_path: &str,
    start_line: usize,
) -> Option<String> {
    remote_url(
        remote,
        branch,
        relative_path,
        Some((start_line, start_line)),
    )
}

fn remote_url(
    remote: Option<&str>,
    reference: &str,
    relative_path: &str,
    lines: Option<(usize, usize)>,
) -> Option<String> {
    if reference.is_empty() {
        return None;
    }
    let remote = normalize_remote(remote?)?;
    let separator = if remote.host.contains("gitlab") {
        "/-/blob/"
    } else if remote.host.contains("github") {
        "/blob/"
    } else {
        return None;
    };
    let encoded_path = relative_path
        .split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    let line_fragment = match lines {
        Some((start_line, end_line)) if start_line == end_line => format!("#L{start_line}"),
        Some((start_line, end_line)) => format!("#L{start_line}-L{end_line}"),
        None => String::new(),
    };
    Some(format!(
        "https://{}{}{}{}/{}{}",
        remote.host, remote.path, separator, reference, encoded_path, line_fragment
    ))
}

struct NormalizedRemote {
    host: String,
    path: String,
}

fn normalize_remote(value: &str) -> Option<NormalizedRemote> {
    let without_scheme = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .or_else(|| value.strip_prefix("ssh://"))
        .unwrap_or(value);
    let without_user = without_scheme
        .strip_prefix("git@")
        .unwrap_or(without_scheme);
    let (host, path) = if let Some((host, path)) = without_user.split_once(':') {
        if !host.contains('/') {
            (host, path)
        } else {
            without_user.split_once('/')?
        }
    } else {
        without_user.split_once('/')?
    };
    let path = format!("/{}", path.trim_matches('/').trim_end_matches(".git"));
    Some(NormalizedRemote {
        host: host.to_ascii_lowercase(),
        path,
    })
}

fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_github_url_from_ssh_remote() {
        assert_eq!(
            remote_file_url(
                Some("git@github.com:acme/example.git"),
                "abc123",
                "src/a file.rs",
                3,
                8
            ),
            Some("https://github.com/acme/example/blob/abc123/src/a%20file.rs#L3-L8".to_owned())
        );
    }

    #[test]
    fn branch_urls_anchor_the_symbol_lines() {
        assert_eq!(
            remote_branch_file_url(
                Some("https://gitlab.com/acme/example.git"),
                "main",
                "src/Common/Migrations/Database27.cs",
                8
            ),
            Some(
                "https://gitlab.com/acme/example/-/blob/main/src/Common/Migrations/Database27.cs#L8"
                    .to_owned()
            )
        );
    }

    #[test]
    fn builds_gitlab_url_from_https_remote() {
        assert_eq!(
            remote_file_url(
                Some("https://gitlab.com/acme/example.git"),
                "abc123",
                "src/lib.rs",
                4,
                4
            ),
            Some("https://gitlab.com/acme/example/-/blob/abc123/src/lib.rs#L4".to_owned())
        );
    }

    #[test]
    fn rejects_non_utf8_git_paths() {
        let error = git_path(b"src/invalid-\xff.rs", Path::new("/work/example")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("tracked source path is not valid UTF-8")
        );
        assert!(error.to_string().contains("/work/example"));
        assert_eq!(
            git_path(b"assets/invalid-\xff.png", Path::new("/work/example")).unwrap(),
            None
        );
    }
}
