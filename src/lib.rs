pub mod config;
mod directories;
pub mod git;
pub mod index;
pub mod language;
pub mod scan;
pub mod search;
mod sha1;
mod stamp;
mod waiting;

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub namespace: Option<String>,
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub parent: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub match_score: u16,
    pub namespace: Option<String>,
    pub parent: Option<String>,
    pub local_path: PathBuf,
    pub relative_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub remote_url: Option<String>,
    pub commit_url: Option<String>,
    pub git_state: Option<String>,
}

/// One printed row: the best symbol of a collapsed group.
#[derive(Debug, Clone)]
pub struct CollapsedResult {
    pub representative: SearchResult,
    /// How many matches the row stands for. Only counted for `Collapse::Type`, which prints it.
    pub match_count: Option<usize>,
}
