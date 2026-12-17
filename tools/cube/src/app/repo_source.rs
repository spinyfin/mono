//! Registered repos whose shared source store is gone.
//!
//! A repo row names the shared jj store (`repos/<repo>`) every workspace of
//! the pool is a secondary workspace of. When that store's directory does not exist (it
//! was deleted by hand, or the row was written by a run that never
//! materialised one) nothing can be leased from the pool and there is
//! nothing to maintain. Such a repo is reported once, as "repo source
//! missing", rather than as a store-upkeep failure on every daily pass:
//! upkeep is skipped for it, and `cube repo remove` deregisters it without
//! `--force` once its leases have expired.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::metadata::RepoRecord;

/// Whether `record` names a shared source store whose directory does not
/// exist at all. A repo with no source configured is not "missing" (it never
/// had one), and a directory that exists but is damaged is not either: that
/// is a real upkeep failure and keeps being reported as one.
pub(super) fn source_store_missing(record: &RepoRecord) -> bool {
    record.source.as_deref().is_some_and(directory_absent)
}

fn directory_absent(source: &Path) -> bool {
    // An unreadable parent is not proof of absence.
    matches!(source.try_exists(), Ok(false))
}

/// A registered repo whose shared source store is missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct RepoSourceMissing {
    pub repo: String,
    pub source: PathBuf,
}

impl RepoSourceMissing {
    pub(super) fn summary(&self) -> String {
        format!(
            "Repo source missing: `{repo}` is registered but its shared store {source} does not exist; store upkeep skips it. \
             Deregister it with `cube repo remove {repo}`.",
            repo = self.repo,
            source = self.source.display(),
        )
    }

    pub(super) fn error_message(&self) -> String {
        format!(
            "repo source missing: `{repo}`'s shared store {source} does not exist, so there is nothing to maintain. \
             Deregister it with `cube repo remove {repo}`.",
            repo = self.repo,
            source = self.source.display(),
        )
    }
}

/// The repo in `record` when its source store is missing.
pub(super) fn missing_source(record: &RepoRecord) -> Option<RepoSourceMissing> {
    if !source_store_missing(record) {
        return None;
    }
    Some(RepoSourceMissing {
        repo: record.repo.clone(),
        source: record.source.clone()?,
    })
}

/// Every repo in `records` whose source store is missing.
pub(super) fn missing_sources(records: &[RepoRecord]) -> Vec<RepoSourceMissing> {
    records.iter().filter_map(missing_source).collect()
}
