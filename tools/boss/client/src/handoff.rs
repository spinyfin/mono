//! App-driven engine upgrade/restart handoff coordination for CLI auto-start.
//!
//! During an app upgrade (or app-initiated engine restart), the macOS app stops
//! the old engine via the `Shutdown` RPC and then spawns the bundled replacement
//! engine. Without explicit coordination, a `boss` or `bossctl` command arriving
//! in the brief gap where the socket is unreachable and the old PID has exited
//! auto-starts a standalone engine that races the app's engine for the instance
//! lock (`engine.pid.instance.lock`).
//!
//! Before sending `Shutdown` (or launching a replacement), the app atomically
//! publishes `<pid_file_path>.handoff` while holding an `O_CLOEXEC` exclusive
//! `flock` on that file descriptor and writing a bounded-lifetime JSON marker
//! ([`EngineHandoffMarker`]). Readers treat a marker as active only when all
//! three conditions hold:
//!
//! 1. The `engine_upgrade_handoff_gate` feature flag is enabled (default ON,
//!    overridable live via `<state_root>/feature-flags.toml`).
//! 2. A live writer still holds `LOCK_EX` on the marker inode (probed with a
//!    non-blocking `LOCK_SH`, so an app crash releases the gate immediately via
//!    kernel fd teardown without waiting out a TTL).
//! 3. `now_epoch_ms < expires_at_epoch_ms`, bounding how long a hung-but-alive
//!    app process can hold off CLI auto-start.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Feature-flag name controlling atomic app-driven engine upgrade handoff.
/// Kept in sync with `boss_feature_flags::ENGINE_UPGRADE_HANDOFF_GATE_FLAG`.
pub const ENGINE_UPGRADE_HANDOFF_GATE_FLAG: &str = "engine_upgrade_handoff_gate";

/// Environment variable passed from the app to the specific child engine
/// launched during an active handoff so standalone engine startup can tell the
/// app's own replacement apart from any concurrent standalone launch.
pub const ENGINE_HANDOFF_TOKEN_ENV: &str = "BOSS_ENGINE_HANDOFF_TOKEN";

/// Environment variable optionally overriding the feature-flags TOML path.
const FEATURE_FLAGS_PATH_ENV: &str = "BOSS_FEATURE_FLAGS_PATH";

/// Filename of the engine's feature-flag override TOML under a state root.
const FEATURE_FLAGS_FILENAME: &str = "feature-flags.toml";

static NEXT_TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

/// On-disk JSON payload of `<pid_file_path>.handoff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineHandoffMarker {
    /// PID of the app process orchestrating the handoff.
    pub app_pid: u32,
    /// PID of the previous engine being shut down, if one was running. While
    /// the marker is active, client connect probes reject connections whose
    /// socket peer PID still matches `replacing_pid` so requests are not written
    /// into a dying engine's unaccepted backlog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacing_pid: Option<u32>,
    /// Per-handoff token passed via [`ENGINE_HANDOFF_TOKEN_ENV`] only to the
    /// child engine launched by this handoff.
    #[serde(default)]
    pub handoff_token: String,
    /// Target frontend socket path the replacement engine will bind.
    pub socket_path: String,
    /// Wall-clock deadline (Unix epoch milliseconds) after which this marker
    /// expires even if the writer still holds `LOCK_EX`.
    pub expires_at_epoch_ms: i64,
}

/// Sibling handoff marker path derived from `pid_file_path` (`<pid_file_path>.handoff`).
pub fn handoff_marker_path(pid_file_path: &str) -> PathBuf {
    PathBuf::from(format!("{pid_file_path}.handoff"))
}

/// Resolve the `feature-flags.toml` path corresponding to an engine endpoint,
/// matching `ServerState`'s `db_path.parent()/feature-flags.toml` derivation
/// across both production and isolated fixture sockets.
pub fn resolve_feature_flags_path(socket_path: &str) -> PathBuf {
    if let Some(raw) = std::env::var_os(FEATURE_FLAGS_PATH_ENV) {
        let trimmed = raw.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if !(boss_log_files::is_test_process()
                && boss_log_files::is_production_shaped(&candidate, FEATURE_FLAGS_FILENAME))
            {
                return candidate;
            }
        }
    }

    if let Some(raw_db) = std::env::var_os("BOSS_DB_PATH") {
        let trimmed = raw_db.to_string_lossy().trim().to_owned();
        if !trimmed.is_empty() {
            let db_path = PathBuf::from(trimmed);
            let is_prod_default = boss_log_files::default_state_db_path()
                .as_deref()
                .is_some_and(|prod| prod == db_path.as_path());
            if !is_prod_default
                && !boss_log_files::is_production_shaped(&db_path, boss_log_files::STATE_DB_FILENAME)
                && let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty())
            {
                return parent.join(FEATURE_FLAGS_FILENAME);
            }
        }
    }

    Path::new(socket_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(FEATURE_FLAGS_FILENAME)
}

/// Read [`ENGINE_UPGRADE_HANDOFF_GATE_FLAG`] from `feature_flags_path` without
/// mutating any state-since sidecar. Missing or unreadable files fall back to
/// the registry default (`true`).
pub fn is_handoff_gate_enabled(feature_flags_path: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(feature_flags_path) else {
        return true;
    };
    parse_bool_flag(&contents, ENGINE_UPGRADE_HANDOFF_GATE_FLAG).unwrap_or(true)
}

fn parse_bool_flag(contents: &str, flag_name: &str) -> Option<bool> {
    for line in contents.lines() {
        let without_comment = line.split('#').next().unwrap_or("").trim();
        if without_comment.is_empty() {
            continue;
        }
        let Some((raw_key, raw_value)) = without_comment.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().trim_matches('"').trim_matches('\'');
        if key != flag_name {
            continue;
        }
        let value = raw_value.trim();
        if value.eq_ignore_ascii_case("false") {
            return Some(false);
        }
        if value.eq_ignore_ascii_case("true") {
            return Some(true);
        }
    }
    None
}

pub fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Return the currently active app handoff marker for `(pid_file_path, feature_flags_path)`,
/// or `None` when the kill switch is off, no marker exists, the writer no longer
/// holds `LOCK_EX` (crashed/finished), or the marker's bounded lifetime expired.
pub fn active_handoff(pid_file_path: &str, feature_flags_path: &Path) -> Option<EngineHandoffMarker> {
    active_handoff_at(pid_file_path, feature_flags_path, current_epoch_ms())
}

pub fn active_handoff_at(
    pid_file_path: &str,
    feature_flags_path: &Path,
    now_epoch_ms: i64,
) -> Option<EngineHandoffMarker> {
    if !is_handoff_gate_enabled(feature_flags_path) {
        return None;
    }
    let path = handoff_marker_path(pid_file_path);
    let mut file = File::open(&path).ok()?;
    if !file_has_exclusive_flock(&file) {
        return None;
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw).ok()?;
    let marker: EngineHandoffMarker = serde_json::from_str(&raw).ok()?;
    if now_epoch_ms >= marker.expires_at_epoch_ms {
        return None;
    }
    Some(marker)
}

/// Non-destructively probe whether another open file description holds
/// `LOCK_EX` on `file`'s inode.
///
/// Acquiring `LOCK_SH | LOCK_NB` succeeds iff NO process holds `LOCK_EX`
/// (and never contends with other concurrent `LOCK_SH` probes); on success we
/// unlock immediately and report `false`. `EWOULDBLOCK` proves a live process
/// still holds `LOCK_EX`.
fn file_has_exclusive_flock(file: &File) -> bool {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid open file descriptor for the duration of the call.
    let rc = unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) };
    if rc == 0 {
        // SAFETY: unlocks the shared lock just acquired on `fd`.
        unsafe {
            let _ = libc::flock(fd, libc::LOCK_UN);
        }
        return false;
    }
    let err = io::Error::last_os_error();
    matches!(err.raw_os_error(), Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN)
}

/// RAII guard that publishes and holds an exclusive-locked `<pid_file_path>.handoff`
/// marker using the same atomic temp-lock-write-fsync-rename protocol as the
/// macOS app's `EngineProcessController`.
#[derive(Debug)]
pub struct HandoffMarkerGuard {
    path: PathBuf,
    marker: EngineHandoffMarker,
    file: File,
    dev: u64,
    ino: u64,
}

impl HandoffMarkerGuard {
    pub fn acquire(
        pid_file_path: &str,
        app_pid: u32,
        replacing_pid: Option<u32>,
        handoff_token: impl Into<String>,
        socket_path: impl Into<String>,
        ttl: Duration,
    ) -> Result<Self> {
        let marker = EngineHandoffMarker {
            app_pid,
            replacing_pid,
            handoff_token: handoff_token.into(),
            socket_path: socket_path.into(),
            expires_at_epoch_ms: current_epoch_ms().saturating_add(i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX)),
        };
        Self::acquire_marker(pid_file_path, marker)
    }

    pub fn acquire_marker(pid_file_path: &str, marker: EngineHandoffMarker) -> Result<Self> {
        let path = handoff_marker_path(pid_file_path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create handoff marker directory {}", parent.display()))?;
        }
        let nonce = NEXT_TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let temp_path = PathBuf::from(format!("{}.tmp.{}.{}", path.display(), std::process::id(), nonce));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
            .with_context(|| format!("create temp handoff marker {}", temp_path.display()))?;

        // Lock BEFORE rename so no reader can ever observe an unlocked marker inode.
        // SAFETY: `file` is a freshly opened valid fd.
        let lock_rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if lock_rc != 0 {
            let err = io::Error::last_os_error();
            let _ = std::fs::remove_file(&temp_path);
            bail!("lock temp handoff marker {}: {err}", temp_path.display());
        }

        let payload = serde_json::to_vec(&marker).context("serialize engine handoff marker")?;
        if let Err(err) = file.write_all(&payload).and_then(|()| file.sync_all()) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(err).with_context(|| format!("write temp handoff marker {}", temp_path.display()));
        }

        let meta = file
            .metadata()
            .with_context(|| format!("stat temp handoff marker {}", temp_path.display()))?;
        if let Err(err) = std::fs::rename(&temp_path, &path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(err).with_context(|| format!("publish handoff marker {}", path.display()));
        }

        Ok(Self {
            path,
            marker,
            file,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    pub fn marker(&self) -> &EngineHandoffMarker {
        &self.marker
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HandoffMarkerGuard {
    fn drop(&mut self) {
        if let Ok(path_meta) = std::fs::symlink_metadata(&self.path)
            && path_meta.dev() == self.dev
            && path_meta.ino() == self.ino
        {
            let _ = std::fs::remove_file(&self.path);
        }
        // SAFETY: `self.file` is still open until struct drop completes after `Drop::drop`.
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_handoff_requires_live_flock_unexpired_deadline_and_enabled_flag() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid").to_string_lossy().into_owned();
        let flags_path = dir.path().join("feature-flags.toml");

        assert_eq!(active_handoff(&pid_path, &flags_path), None);

        let guard = HandoffMarkerGuard::acquire(
            &pid_path,
            4242,
            Some(1111),
            "tok-1",
            "/tmp/test.sock",
            Duration::from_secs(60),
        )
        .unwrap();
        let observed = active_handoff(&pid_path, &flags_path).expect("locked unexpired marker is active");
        assert_eq!(observed.app_pid, 4242);
        assert_eq!(observed.replacing_pid, Some(1111));
        assert_eq!(observed.handoff_token, "tok-1");

        // Runtime kill switch in feature-flags.toml disables the gate immediately.
        std::fs::write(&flags_path, "engine_upgrade_handoff_gate = false # runtime off\n").unwrap();
        assert_eq!(active_handoff(&pid_path, &flags_path), None);

        std::fs::write(&flags_path, "engine_upgrade_handoff_gate = true\n").unwrap();
        assert!(active_handoff(&pid_path, &flags_path).is_some());

        // Past `expires_at_epoch_ms`, even a locked marker expires.
        let after_expiry = guard.marker().expires_at_epoch_ms + 1;
        assert_eq!(active_handoff_at(&pid_path, &flags_path, after_expiry), None);

        // Dropping the guard releases LOCK_EX and unlinks the marker.
        drop(guard);
        assert!(!handoff_marker_path(&pid_path).exists());
        assert_eq!(active_handoff(&pid_path, &flags_path), None);
    }

    #[test]
    fn unlocked_orphan_marker_from_crashed_writer_is_ignored_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid").to_string_lossy().into_owned();
        let flags_path = dir.path().join("feature-flags.toml");
        let marker = EngineHandoffMarker {
            app_pid: 9999,
            replacing_pid: Some(8888),
            handoff_token: "crashed-token".into(),
            socket_path: "/tmp/test.sock".into(),
            expires_at_epoch_ms: current_epoch_ms() + 60_000,
        };
        // Simulate a file left on disk after SIGKILL closed the writer's fd.
        std::fs::write(handoff_marker_path(&pid_path), serde_json::to_vec(&marker).unwrap()).unwrap();

        assert_eq!(
            active_handoff(&pid_path, &flags_path),
            None,
            "an unlocked marker file must never stall CLI auto-start"
        );
    }

    #[test]
    fn guard_drop_does_not_unlink_a_newer_marker_inode() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid").to_string_lossy().into_owned();
        let flags_path = dir.path().join("feature-flags.toml");

        let first = HandoffMarkerGuard::acquire(
            &pid_path,
            100,
            None,
            "tok-old",
            "/tmp/test.sock",
            Duration::from_secs(60),
        )
        .unwrap();
        let second = HandoffMarkerGuard::acquire(
            &pid_path,
            200,
            Some(100),
            "tok-new",
            "/tmp/test.sock",
            Duration::from_secs(60),
        )
        .unwrap();

        drop(first);
        let observed = active_handoff(&pid_path, &flags_path).expect("newer marker must survive older guard drop");
        assert_eq!(observed.app_pid, 200);
        assert_eq!(observed.handoff_token, "tok-new");

        drop(second);
        assert!(!handoff_marker_path(&pid_path).exists());
    }
}
