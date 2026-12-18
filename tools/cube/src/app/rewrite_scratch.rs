//! Scratch directories of staged store rewrites. A rewrite removes its own on
//! exit; one that was killed leaves it behind for the pool GC to collect.
//!
//! A directory that holds [`PRODUCED_HEADS`] is the exception while store
//! upkeep converges (`CUBE_STORE_GC_CONVERGE`): the rewrite it was made for
//! also wrote operation files into the shared store, and that file is the
//! only record of which. The repo's next upkeep pass deletes those files and
//! then the directory, so it is left alone here however old it is.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::app::store_gc::store_gc_lock_path;
use crate::audit;
use crate::lock::RepoLock;

pub(super) const PREFIX: &str = "cube-rewrite-";

/// Inside a scratch directory: the rewritten heads it produced, one per line.
/// A later upkeep pass reads it to delete what a killed pass left in the
/// store.
pub(super) const PRODUCED_HEADS: &str = "cube-produced-heads";

const MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Remove `repo`'s abandoned rewrite directories. A rewrite only runs under the
/// repo's store GC lock, so holding that lock proves no live rewrite owns one.
pub(super) fn remove_abandoned(repo: &str, source: &Path, database_path: Option<&Path>, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(source.join(".jj")) else {
        return;
    };
    // With the record gone, the operation files it names would wait for a
    // collection instead of the next pass.
    let swept_by_upkeep = crate::app::store_gc_quiet::converge_enabled();
    let stale: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(PREFIX))
        .filter(|entry| !(swept_by_upkeep && entry.path().join(PRODUCED_HEADS).is_file()))
        // `file_type` and `metadata` describe a symlink itself, not its target.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age >= MIN_AGE))
        })
        .map(|entry| entry.path())
        .collect();
    if stale.is_empty() {
        return;
    }
    let _lock = match store_gc_lock_path(repo, database_path).and_then(|path| RepoLock::try_acquire(&path)) {
        Ok(Some(lock)) => lock,
        Ok(None) => return,
        Err(error) => {
            eprintln!("cube: auto gc: cannot check rewrite ownership for {repo}: {error}");
            return;
        }
    };
    for path in stale {
        // Removes the links into the real store, never what they point at.
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                eprintln!("cube: auto gc: removed abandoned {}", path.display());
                audit!(
                    database_path,
                    "repo.rewrite_scratch_removed",
                    repo = repo,
                    path = path.display().to_string()
                );
            }
            // Another pass removed it between the scan and the lock.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("cube: auto gc: cannot remove {}: {error}", path.display()),
        }
    }
}

#[cfg(test)]
#[path = "rewrite_scratch_tests.rs"]
mod tests;
