//! Conservative collection of the default jj commit-index cache.
//!
//! The caller holds the separate cube-index-gc lock (never the store's lease
//! lock) and proves a quiet instant after operation collection. Stock jj does
//! not participate in this lock. Its write-before-link protocol is protected
//! by a 24-hour age floor and by inspecting the inode actually quarantined,
//! immediately after each rename. Recovery restores rather than guesses.
mod format;
mod quarantine;
mod scan;

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::Serialize;

pub use quarantine::{LOCK, QUARANTINE, recover};
use scan::{Scan, old};

pub const GRACE: Duration = Duration::from_secs(24 * 60 * 60);
const BATCH: usize = 256;

#[derive(Debug, Clone, Default, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub struct Report {
    pub entries_removed: u64,
    pub segments_removed: u64,
    /// Allocated bytes on Unix, so tiny operation links include disk blocks.
    pub bytes_freed: u64,
    pub restored: u64,
    pub unreadable: u64,
    pub deferred: bool,
    /// Bounded diagnostics; unreadable counts every reported failure.
    pub errors: Vec<String>,
}

impl Report {
    fn problem(&mut self, error: impl std::fmt::Display) {
        self.unreadable += 1;
        if self.errors.len() < 32 {
            self.errors.push(error.to_string());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Point {
    SegmentsScanned,
    Scanned,
    BeforeMove,
    Moved,
    BatchMoved,
}

/// Collect after successful operation GC. `quiet` must establish an instant
/// with no jj on this store AFTER operations were removed; unknown is false.
/// The caller must serialize this and recover() with LOCK. Disabling removes
/// no new files, but still settles a previously interrupted pass.
pub fn collect(repo: &Path, enabled: bool, quiet: impl FnOnce() -> bool) -> Report {
    collect_inner(repo, enabled, quiet, SystemTime::now(), |_, _| {})
}

fn collect_inner(
    repo: &Path,
    enabled: bool,
    quiet: impl FnOnce() -> bool,
    now: SystemTime,
    mut observe: impl FnMut(Point, &Path),
) -> Report {
    let mut report = recover(repo);
    if report.unreadable != 0 || !enabled {
        return report;
    }
    if !quiet() {
        report.deferred = true;
        return report;
    }
    let result = (|| {
        let cutoff = now
            .checked_sub(GRACE)
            .ok_or_else(|| format::invalid("invalid collection clock"))?;
        let mut scan = Scan::load(repo, cutoff)?;
        observe(Point::SegmentsScanned, repo);
        // Validate the entire known layout before removing even a stale link.
        scan.validate_links(repo)?;
        for directory in scan.directories.clone() {
            for entry in fs::read_dir(repo.join("index").join(&directory))? {
                let entry = entry?;
                if format::temporary(&entry)? {
                    continue;
                }
                let path = entry.path();
                let name = format::id(entry.file_name().as_encoded_bytes())?;
                if operation_exists(repo, &name)? || !old(&format::regular(&path)?, cutoff)? {
                    continue;
                }
                let saved = move_old(repo, &directory, &name, cutoff, &mut report, &mut observe)?;
                if let Some(saved) = saved {
                    // Recheck the operation after moving the actual entry, too.
                    if operation_exists(repo, &name)? {
                        put_back(repo, &directory, &name, &mut report)?;
                    } else {
                        remove_saved(&saved, &mut report)?;
                        report.entries_removed += 1;
                    }
                }
            }
        }
        scan.refresh_roots(repo)?;
        observe(Point::Scanned, repo);
        let candidates = scan.candidates();
        for batch in candidates.chunks(BATCH) {
            let mut moved = Vec::new();
            for name in batch {
                if scan.reachable.contains(name) {
                    continue;
                }
                if move_old(repo, "segments", name, cutoff, &mut report, &mut observe)?.is_some() {
                    moved.push(name);
                } else {
                    // A fresh rewrite protects its complete dependency chain,
                    // including parents already quarantined in this batch.
                    scan.mark(repo, name.clone())?;
                }
            }
            observe(Point::BatchMoved, repo);
            // Read every entry directory, including old and new formats in a
            // mixed-version store. Unchanged links reuse parsed dependencies.
            // Any failure exits to conservative recovery of the whole batch.
            scan.refresh_roots(repo)?;
            for name in moved {
                if scan.reachable.contains(name) {
                    put_back(repo, "segments", name, &mut report)?;
                } else {
                    remove_saved(&quarantine::location(repo, "segments", name), &mut report)?;
                    report.segments_removed += 1;
                }
            }
            quarantine::tidy(repo);
        }
        Ok::<_, io::Error>(())
    })();
    if let Err(error) = result {
        report.problem(error);
        let recovered = recover(repo);
        report.restored += recovered.restored;
        report.unreadable += recovered.unreadable;
        report
            .errors
            .extend(recovered.errors.into_iter().take(32 - report.errors.len()));
    }
    quarantine::tidy(repo);
    report
}

fn operation_exists(repo: &Path, name: &str) -> io::Result<bool> {
    // SimpleOpStore synthesizes the all-zero root operation in both supported
    // jj versions. It is permanent despite having no file under operations/.
    if name.bytes().all(|byte| byte == b'0') {
        return Ok(true);
    }
    match format::regular(&repo.join("op_store/operations").join(name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn move_old(
    repo: &Path,
    directory: &str,
    name: &str,
    cutoff: SystemTime,
    report: &mut Report,
    observe: &mut impl FnMut(Point, &Path),
) -> io::Result<Option<std::path::PathBuf>> {
    let live = repo.join("index").join(directory).join(name);
    let saved = quarantine::location(repo, directory, name);
    fs::create_dir_all(saved.parent().unwrap())?;
    if !old(&format::regular(&live)?, cutoff)? {
        return Ok(None);
    }
    observe(Point::BeforeMove, &live);
    fs::rename(&live, &saved)?;
    observe(Point::Moved, &saved);
    // Nothing else, in particular no next rename, happens before this check.
    // jj can replace the content-addressed path after our last metadata read.
    if !old(&format::regular(&saved)?, cutoff)? {
        put_back(repo, directory, name, report)?;
        return Ok(None);
    }
    Ok(Some(saved))
}

fn put_back(repo: &Path, directory: &str, name: &str, report: &mut Report) -> io::Result<()> {
    quarantine::restore(repo, directory, name)?;
    report.restored += 1;
    Ok(())
}

fn remove_saved(path: &Path, report: &mut Report) -> io::Result<()> {
    let meta = format::regular(path)?;
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    };
    #[cfg(not(unix))]
    let bytes = meta.len();
    fs::remove_file(path)?;
    report.bytes_freed += bytes;
    Ok(())
}

#[cfg(test)]
mod tests;
