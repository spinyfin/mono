//! Registered repos whose shared source store is gone.
//!
//! A repo row names the shared jj store (`repos/<repo>`) every workspace of
//! the pool is a secondary workspace of. When that store's `.jj` directory does not exist (it
//! was deleted by hand, or the row was written by a run that never
//! materialised one) nothing can be leased from the pool and there is
//! nothing to maintain. Such a repo is reported once, as "repo source
//! missing", rather than as a store-upkeep failure on every daily pass:
//! upkeep is skipped for it, and `cube repo remove` deregisters it without
//! `--force` once its leases have expired.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::metadata::RepoRecord;

/// Whether the shared source has no `.jj` at all. A present but damaged
/// `.jj` remains a real upkeep failure; an unreadable path is not proof of absence.
pub(super) fn source_store_missing(record: &RepoRecord) -> bool {
    record
        .source
        .as_deref()
        .is_some_and(|source| directory_absent(&source.join(".jj")))
}

/// Whether the periodic pool pass can start detached store upkeep for this
/// repo. The pool-GC trigger uses the same predicate so a repo the spawn
/// loop never services cannot keep re-running the full pass.
pub(super) fn eligible_for_store_upkeep(record: &RepoRecord) -> bool {
    record.source.is_some() && !source_store_missing(record)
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
    pub origin: String,
}

impl RepoSourceMissing {
    pub(super) fn summary(&self) -> String {
        format!(
            "Repo source missing: `{repo}` is registered but its shared store {source} has no .jj directory; store upkeep skips it. \
             Recreate it with `cube repo ensure --origin {origin}`, or deregister it with `cube repo remove {repo}`.",
            repo = self.repo,
            source = self.source.display(),
            origin = self.origin,
        )
    }

    pub(super) fn error_message(&self) -> String {
        format!(
            "repo source missing: `{repo}`'s shared store {source} has no .jj directory, so there is nothing to maintain. \
             Recreate it with `cube repo ensure --origin {origin}`, or deregister it with `cube repo remove {repo}`.",
            repo = self.repo,
            source = self.source.display(),
            origin = self.origin,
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
        origin: record.origin.clone(),
    })
}

/// Every repo in `records` whose source store is missing.
pub(super) fn missing_sources(records: &[RepoRecord]) -> Vec<RepoSourceMissing> {
    records.iter().filter_map(missing_source).collect()
}
