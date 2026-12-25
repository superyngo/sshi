use std::collections::{HashMap, HashSet};

use crate::config::schema::SyncEntry;

pub(crate) type RecursiveEntry<'a> = (&'a SyncEntry, HashSet<String>, Option<&'a str>);

pub(crate) type PathSourceMap<'a> = HashMap<String, Option<&'a str>>;

#[derive(Debug, Clone)]
pub(crate) struct FileInfo {
    pub(crate) host: String,
    pub(crate) mtime: i64,
    pub(crate) hash: String,
    /// Windows Hidden (2) and System (4) bits; 0 elsewhere (B127).
    pub(crate) attrs: u32,
}

pub(crate) struct CollectResult {
    pub(crate) found: Vec<FileInfo>,
    pub(crate) missing: Vec<String>,
    /// Hosts whose metadata query failed: `(host, reason)`. Their state is
    /// unknown, so they are neither source nor target.
    #[allow(dead_code)]
    pub(crate) failed: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) struct SyncDecision {
    pub(crate) path: String,
    pub(crate) source_host: String,
    pub(crate) target_hosts: Vec<String>,
    pub(crate) synced_hosts: Vec<String>,
    pub(crate) reason: String,
    /// Targets whose Hidden/System bits the upload has to put back (B127).
    pub(crate) keep_attrs: Vec<(String, u32)>,
}

pub(crate) type SkipInfo = Option<(String, String)>;

pub(crate) enum SyncOutputStyle {
    Verbose,
    Quiet,
}

impl SyncOutputStyle {
    pub(crate) fn is_verbose(&self) -> bool {
        matches!(self, SyncOutputStyle::Verbose)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Unlisted {
    /// The listing hit an error.
    Unreadable,
    /// A name with a newline, which the line-based listing cannot carry (B112).
    Newline,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DirExpandResult {
    File,
    Directory(Vec<String>),
    /// A directory not listed in full: the files found, and why others are not.
    Partial(Vec<String>, Vec<Unlisted>),
    Missing,
}

#[derive(Debug, Clone)]
pub(crate) struct SingleFileResult {
    pub(crate) found: Option<FileInfo>,
    pub(crate) is_missing: bool,
}

pub(crate) struct BatchCollectResult {
    pub(crate) per_file: HashMap<String, CollectResult>,
    /// Hosts whose batch query failed: `(host, reason)`.
    #[allow(dead_code)]
    pub(crate) failed: Vec<(String, String)>,
}
