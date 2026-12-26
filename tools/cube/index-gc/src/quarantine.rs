use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::Report;
use crate::format::{id, invalid, regular};

pub const QUARANTINE: &str = "cube-index-quarantine";
pub const LOCK: &str = "cube-index-gc.lock";

pub(crate) fn location(repo: &Path, directory: &str, name: &str) -> PathBuf {
    repo.join(QUARANTINE).join(directory).join(name)
}

fn identical(a: &Path, b: &Path) -> io::Result<bool> {
    if regular(a)?.len() != regular(b)?.len() {
        return Ok(false);
    }
    let mut a = File::open(a)?;
    let mut b = File::open(b)?;
    let mut left = [0; 8192];
    let mut right = [0; 8192];
    loop {
        let count = a.read(&mut left)?;
        b.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] {
            return Ok(false);
        }
        if count == 0 {
            return Ok(true);
        }
    }
}

/// Hard-linking is an atomic no-clobber restore. A concurrent jj rename wins
/// without its newly published file ever being overwritten by our old copy.
pub(crate) fn restore(repo: &Path, directory: &str, name: &str) -> io::Result<()> {
    let saved = location(repo, directory, name);
    let live = repo.join("index").join(directory).join(name);
    regular(&saved)?;
    fs::create_dir_all(live.parent().unwrap())?;
    match fs::hard_link(&saved, &live) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !identical(&saved, &live)? {
                return Err(invalid(format!(
                    "different live file; preserving quarantine copy: {}",
                    live.display()
                )));
            }
        }
        Err(error) => return Err(error),
    }
    fs::remove_file(saved)
}

pub(crate) fn tidy(repo: &Path) {
    for directory in ["operations", "op_links", "segments"] {
        let _ = fs::remove_dir(repo.join(QUARANTINE).join(directory));
    }
    let _ = fs::remove_dir(repo.join(QUARANTINE));
}

/// Requires the caller to hold LOCK. Recovery intentionally restores every
/// file: after a crash neither an old scan nor its process observation proves
/// that a segment is unused. It works with removals disabled, too.
pub fn recover(repo: &Path) -> Report {
    let mut report = Report::default();
    let entries = match fs::read_dir(repo.join(QUARANTINE)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return report,
        Err(error) => {
            report.problem(error);
            return report;
        }
    };
    for result in entries {
        let result = (|| {
            let entry = result?;
            let directory = entry
                .file_name()
                .into_string()
                .map_err(|_| invalid("non-UTF8 quarantine directory"))?;
            if !matches!(directory.as_str(), "operations" | "op_links" | "segments") || !entry.file_type()?.is_dir() {
                return Err(invalid("unrecognised quarantine directory"));
            }
            for entry in fs::read_dir(entry.path())? {
                let result = (|| {
                    let entry = entry?;
                    let name = id(entry.file_name().as_encoded_bytes())?;
                    restore(repo, &directory, &name)
                })();
                match result {
                    Ok(()) => report.restored += 1,
                    Err(error) => report.problem(error),
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            report.problem(error);
        }
    }
    tidy(repo);
    report
}
