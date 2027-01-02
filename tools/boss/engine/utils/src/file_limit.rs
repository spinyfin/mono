//! The process's open-file limit.
//!
//! A process started from a macOS app inherits a soft limit of 256 open files,
//! and so does everything it starts — including the tmux server, which holds a
//! pseudo-terminal and several descriptors per worker.

use std::io;

/// Soft open-file limit asked for when raising it.
pub const WANTED_OPEN_FILES: u64 = 4096;

/// The soft limit to set, or `None` when the current one is already as high as
/// it should or can be.
fn target_soft_limit(soft: u64, hard: u64) -> Option<u64> {
    let target = WANTED_OPEN_FILES.min(hard);
    (target > soft).then_some(target)
}

/// Raise this process's soft open-file limit toward [`WANTED_OPEN_FILES`], never
/// lowering it. Processes started afterwards inherit it. Returns the previous
/// and new soft limits when it changed.
pub fn raise_open_file_limit() -> io::Result<Option<(u64, u64)>> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable `rlimit` for the whole call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let previous = limit.rlim_cur;
    let Some(target) = target_soft_limit(previous, limit.rlim_max) else {
        return Ok(None);
    };
    limit.rlim_cur = target;
    // SAFETY: `limit` is a valid `rlimit` for the whole call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some((previous, target)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_a_low_limit_and_never_lowers_a_high_one() {
        assert_eq!(target_soft_limit(256, u64::MAX), Some(WANTED_OPEN_FILES));
        assert_eq!(target_soft_limit(256, 1024), Some(1024));
        assert_eq!(target_soft_limit(WANTED_OPEN_FILES, u64::MAX), None);
        assert_eq!(target_soft_limit(100_000, u64::MAX), None);
        assert_eq!(target_soft_limit(1024, 512), None);
    }
}
