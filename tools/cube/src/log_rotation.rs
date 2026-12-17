//! Size-based rotation for the append-only logs of cube's detached passes.

use std::path::{Path, PathBuf};

use crate::lock::RepoLock;

/// A log is rotated before a new writer opens it once it reaches this size.
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Rotated files kept as `<log>.1` (newest) to `<log>.4` (oldest), so each log
/// retains about 25 MiB of history.
const ROTATED_FILES: usize = 4;

/// Shift `log` to `<log>.1` if it has grown past the limit. Best effort: a
/// failed rotation is reported and the caller keeps appending.
pub(crate) fn rotate(log: &Path) {
    if let Err(error) = rotate_at(log, MAX_LOG_BYTES, ROTATED_FILES) {
        eprintln!("cube: warning: cannot rotate {}: {error}", log.display());
    }
}

fn suffixed(log: &Path, suffix: &str) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn rotate_at(log: &Path, max_bytes: u64, keep: usize) -> std::io::Result<()> {
    let too_large = || std::fs::metadata(log).is_ok_and(|meta| meta.len() >= max_bytes);
    if !too_large() {
        return Ok(());
    }
    // Two spawners must not both shift the files; the loser just appends.
    let lock = RepoLock::try_acquire(&suffixed(log, ".rotate-lock")).map_err(std::io::Error::other)?;
    if lock.is_none() || !too_large() {
        return Ok(());
    }
    for index in (1..keep).rev() {
        let from = suffixed(log, &format!(".{index}"));
        match std::fs::rename(from, suffixed(log, &format!(".{}", index + 1))) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    std::fs::rename(log, suffixed(log, ".1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_under_the_limit_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("pass.log");
        std::fs::write(&log, "short").unwrap();
        rotate_at(&log, 100, 2).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "short");
        assert!(!suffixed(&log, ".1").exists());
    }

    #[test]
    fn rotation_shifts_history_and_drops_the_oldest_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("pass.log");
        for content in ["first", "second", "third"] {
            std::fs::write(&log, content).unwrap();
            rotate_at(&log, 1, 2).unwrap();
        }
        assert!(!log.exists());
        assert_eq!(std::fs::read_to_string(suffixed(&log, ".1")).unwrap(), "third");
        assert_eq!(std::fs::read_to_string(suffixed(&log, ".2")).unwrap(), "second");
        assert!(!suffixed(&log, ".3").exists());
    }
}
