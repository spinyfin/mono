//! Engine-side deferral for active app-driven upgrade/restart handoffs.
//!
//! Primary deferral happens in `boss-client` before spawning an engine. This
//! pre-lock check closes the remaining simultaneous-start window where a
//! standalone `boss-engine` process was already spawned just before the macOS
//! app published `<pid_file>.handoff` (or was invoked directly while a handoff
//! is underway): any process lacking the active marker's
//! `BOSS_ENGINE_HANDOFF_TOKEN` exits before `PidFileGuard::acquire` instead of
//! stealing the instance lock from the app's replacement engine.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use serde::Deserialize;

const ENGINE_HANDOFF_TOKEN_ENV: &str = "BOSS_ENGINE_HANDOFF_TOKEN";

#[derive(Debug, Deserialize)]
struct EngineHandoffMarker {
    app_pid: u32,
    #[serde(default)]
    handoff_token: String,
    expires_at_epoch_ms: i64,
}

/// Return `Some(app_pid)` when an active app-driven handoff owns `<pid_path>.handoff`
/// and this process is *not* the app's authorized replacement engine.
pub(super) fn foreign_app_handoff_holder(pid_path: &Path, db_path: &Path, cwd: &Path) -> Option<u32> {
    let state_root = db_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(cwd);
    let flags_path = boss_feature_flags::FeatureFlagsStore::default_path(state_root);
    if !boss_feature_flags::FeatureFlagsStore::new(flags_path)
        .peek_enabled(boss_feature_flags::ENGINE_UPGRADE_HANDOFF_GATE_FLAG)
    {
        return None;
    }

    let inherited_token = std::env::var(ENGINE_HANDOFF_TOKEN_ENV).ok();
    let inherited_app_pid = std::env::var("BOSS_APP_PID")
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    foreign_app_handoff_holder_with(
        pid_path,
        inherited_token.as_deref(),
        inherited_app_pid,
        current_epoch_ms(),
    )
}

fn foreign_app_handoff_holder_with(
    pid_path: &Path,
    inherited_token: Option<&str>,
    inherited_app_pid: Option<u32>,
    now_epoch_ms: i64,
) -> Option<u32> {
    let handoff_path = handoff_marker_path(pid_path);
    let mut file = File::open(handoff_path).ok()?;
    match FileExt::try_lock_shared(&file) {
        Ok(true) => {
            let _ = FileExt::unlock(&file);
            return None;
        }
        Ok(false) => {}
        Err(_) => return None,
    }

    let mut raw = String::new();
    file.read_to_string(&mut raw).ok()?;
    let marker: EngineHandoffMarker = serde_json::from_str(&raw).ok()?;
    if now_epoch_ms >= marker.expires_at_epoch_ms {
        return None;
    }

    let authorized = if !marker.handoff_token.is_empty() {
        inherited_token == Some(marker.handoff_token.as_str())
    } else {
        inherited_app_pid == Some(marker.app_pid)
    };
    (!authorized).then_some(marker.app_pid)
}

fn handoff_marker_path(pid_path: &Path) -> PathBuf {
    let mut path = pid_path.as_os_str().to_owned();
    path.push(".handoff");
    PathBuf::from(path)
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn lock_and_write_marker(pid_path: &Path, json: &str) -> File {
        let marker_path = handoff_marker_path(pid_path);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&marker_path)
            .unwrap();
        assert!(FileExt::try_lock_exclusive(&file).unwrap());
        file.write_all(json.as_bytes()).unwrap();
        file.sync_all().unwrap();
        file
    }

    #[test]
    fn standalone_defers_while_authorized_app_child_proceeds() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid");
        let _held = lock_and_write_marker(
            &pid_path,
            r#"{"app_pid":31382,"handoff_token":"secret-handoff","socket_path":"/tmp/x.sock","expires_at_epoch_ms":2000}"#,
        );

        // Standalone launch (no token) is blocked by app pid 31382.
        assert_eq!(
            foreign_app_handoff_holder_with(&pid_path, None, None, 1000),
            Some(31382)
        );
        // Wrong token (even with matching BOSS_APP_PID inherited from an old shell) is blocked.
        assert_eq!(
            foreign_app_handoff_holder_with(&pid_path, Some("wrong"), Some(31382), 1000),
            Some(31382)
        );
        // Matching handoff token proceeds.
        assert_eq!(
            foreign_app_handoff_holder_with(&pid_path, Some("secret-handoff"), Some(31382), 1000),
            None
        );
        // Expired marker does not block standalone launch.
        assert_eq!(foreign_app_handoff_holder_with(&pid_path, None, None, 2000), None);
    }

    #[test]
    fn unlocked_marker_never_blocks_standalone_startup() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid");
        std::fs::write(
            handoff_marker_path(&pid_path),
            r#"{"app_pid":31382,"handoff_token":"secret","socket_path":"/tmp/x.sock","expires_at_epoch_ms":999999}"#,
        )
        .unwrap();

        assert_eq!(foreign_app_handoff_holder_with(&pid_path, None, None, 1000), None);
    }
}
