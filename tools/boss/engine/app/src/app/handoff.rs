//! Engine-side deferral for active app-driven upgrade/restart handoffs.
//!
//! Primary deferral happens in `boss-client` before spawning an engine. This
//! startup gate closes the remaining simultaneous-start window where a
//! standalone `boss-engine` process was already spawned just before the macOS
//! app published `<pid_file>.handoff` (or was invoked directly while a handoff
//! is underway).
//!
//! Synchronization with app handoff publication uses store-load ordering over
//! `<pid_file>` and `<pid_file>.handoff`:
//! 1. Standalone startup checks `<pid_file>.handoff` before touching the
//!    instance lock, exiting early when a foreign handoff is already active.
//! 2. After acquiring `PidFileGuard` (which takes `LOCK_EX` on
//!    `<pid_file>.instance.lock` and writes + fsyncs `<pid_file>`), startup
//!    re-checks `<pid_file>.handoff` *before* calling `hold_until_process_exit`.
//!    If a foreign handoff appeared while standalone startup was preempted,
//!    dropping `PidFileGuard` immediately unlinks `<pid_file>` and releases
//!    `<pid_file>.instance.lock` so the app's replacement engine takes ownership.
//! 3. An authorized replacement engine (carrying the active marker's
//!    `BOSS_ENGINE_HANDOFF_TOKEN`) retries `AlreadyHeld` briefly so it never
//!    fails if it races the microsecond window while a preempted standalone
//!    engine is dropping its guard after step 2.

use std::path::Path;
use std::time::{Duration, Instant};

use boss_engine_handoff::{ENGINE_HANDOFF_TOKEN_ENV, EngineHandoffMarker, active_handoff_at, current_epoch_ms};

use super::pid_file::{AcquireError, PidFileGuard};

const AUTHORIZED_LOCK_RETRY_TIMEOUT: Duration = Duration::from_millis(500);
const AUTHORIZED_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(super) enum StartupLockOutcome {
    Acquired(PidFileGuard),
    DeferredToAppHandoff { app_pid: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffObservation {
    None,
    AuthorizedAppChild,
    ForeignAppHandoff { app_pid: u32 },
}

/// Acquire `PidFileGuard` for `pid_path` while synchronizing with any active
/// app-driven handoff on `<pid_path>.handoff`.
pub(super) fn acquire_pid_file_with_handoff_gate(
    pid_path: &Path,
    db_path: &Path,
    cwd: &Path,
) -> Result<StartupLockOutcome, AcquireError> {
    let state_root = db_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(cwd);
    let flags_path = boss_feature_flags::FeatureFlagsStore::default_path(state_root);
    let inherited_token = std::env::var(ENGINE_HANDOFF_TOKEN_ENV).ok();
    let inherited_app_pid = std::env::var("BOSS_APP_PID")
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    acquire_pid_file_with_handoff_gate_with(
        pid_path,
        &flags_path,
        inherited_token.as_deref(),
        inherited_app_pid,
        current_epoch_ms,
        AUTHORIZED_LOCK_RETRY_TIMEOUT,
        || {},
    )
}

fn acquire_pid_file_with_handoff_gate_with(
    pid_path: &Path,
    feature_flags_path: &Path,
    inherited_token: Option<&str>,
    inherited_app_pid: Option<u32>,
    now_epoch_ms: impl Fn() -> i64,
    authorized_lock_retry_timeout: Duration,
    after_initial_check: impl FnOnce(),
) -> Result<StartupLockOutcome, AcquireError> {
    let initial = observe_handoff(
        pid_path,
        feature_flags_path,
        inherited_token,
        inherited_app_pid,
        now_epoch_ms(),
    );
    if let HandoffObservation::ForeignAppHandoff { app_pid } = initial {
        return Ok(StartupLockOutcome::DeferredToAppHandoff { app_pid });
    }

    after_initial_check();

    let guard = acquire_with_authorized_retry(
        pid_path,
        initial == HandoffObservation::AuthorizedAppChild,
        authorized_lock_retry_timeout,
    );
    let guard = match guard {
        Ok(guard) => guard,
        Err(err @ AcquireError::AlreadyHeld { .. }) => {
            if let HandoffObservation::ForeignAppHandoff { app_pid } = observe_handoff(
                pid_path,
                feature_flags_path,
                inherited_token,
                inherited_app_pid,
                now_epoch_ms(),
            ) {
                return Ok(StartupLockOutcome::DeferredToAppHandoff { app_pid });
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    // Re-check after acquiring `<pid_path>.instance.lock` and writing+fsyncing
    // `<pid_path>`. If a foreign app handoff published `<pid_path>.handoff`
    // while we were preempted after the initial observation, drop `guard`
    // immediately so the app's replacement engine can take the instance lock.
    if let HandoffObservation::ForeignAppHandoff { app_pid } = observe_handoff(
        pid_path,
        feature_flags_path,
        inherited_token,
        inherited_app_pid,
        now_epoch_ms(),
    ) {
        drop(guard);
        return Ok(StartupLockOutcome::DeferredToAppHandoff { app_pid });
    }

    Ok(StartupLockOutcome::Acquired(guard))
}

fn acquire_with_authorized_retry(
    pid_path: &Path,
    authorized_handoff_child: bool,
    retry_timeout: Duration,
) -> Result<PidFileGuard, AcquireError> {
    let deadline = authorized_handoff_child.then(|| Instant::now() + retry_timeout);
    loop {
        match PidFileGuard::acquire(pid_path) {
            Ok(guard) => return Ok(guard),
            Err(AcquireError::AlreadyHeld { .. }) if deadline.is_some_and(|d| Instant::now() < d) => {
                std::thread::sleep(AUTHORIZED_LOCK_RETRY_INTERVAL);
            }
            Err(err) => return Err(err),
        }
    }
}

fn observe_handoff(
    pid_path: &Path,
    feature_flags_path: &Path,
    inherited_token: Option<&str>,
    inherited_app_pid: Option<u32>,
    now_epoch_ms: i64,
) -> HandoffObservation {
    let Some(marker) = active_handoff_at(pid_path, feature_flags_path, now_epoch_ms) else {
        return HandoffObservation::None;
    };
    classify_marker(&marker, inherited_token, inherited_app_pid)
}

fn classify_marker(
    marker: &EngineHandoffMarker,
    inherited_token: Option<&str>,
    inherited_app_pid: Option<u32>,
) -> HandoffObservation {
    let authorized = if !marker.handoff_token.is_empty() {
        inherited_token == Some(marker.handoff_token.as_str())
    } else {
        inherited_app_pid == Some(marker.app_pid)
    };
    if authorized {
        HandoffObservation::AuthorizedAppChild
    } else {
        HandoffObservation::ForeignAppHandoff {
            app_pid: marker.app_pid,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_handoff::{HandoffMarkerGuard, handoff_marker_path};
    use std::sync::{Arc, Barrier};

    #[test]
    fn standalone_defers_while_authorized_app_child_proceeds() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid");
        let flags_path = dir.path().join("feature-flags.toml");
        let _held = HandoffMarkerGuard::acquire_marker(
            &pid_path,
            EngineHandoffMarker {
                app_pid: 31382,
                replacing_pid: None,
                handoff_token: "secret-handoff".into(),
                socket_path: "/tmp/x.sock".into(),
                expires_at_epoch_ms: 2000,
            },
        )
        .unwrap();

        // Standalone launch (no token) is blocked by app pid 31382.
        assert_eq!(
            observe_handoff(&pid_path, &flags_path, None, None, 1000),
            HandoffObservation::ForeignAppHandoff { app_pid: 31382 }
        );
        // Wrong token (even with matching BOSS_APP_PID inherited from an old shell) is blocked.
        assert_eq!(
            observe_handoff(&pid_path, &flags_path, Some("wrong"), Some(31382), 1000),
            HandoffObservation::ForeignAppHandoff { app_pid: 31382 }
        );
        // Matching handoff token proceeds.
        assert_eq!(
            observe_handoff(&pid_path, &flags_path, Some("secret-handoff"), Some(31382), 1000),
            HandoffObservation::AuthorizedAppChild
        );
        // Expired marker does not block standalone launch.
        assert_eq!(
            observe_handoff(&pid_path, &flags_path, None, None, 2000),
            HandoffObservation::None
        );
    }

    #[test]
    fn unlocked_marker_never_blocks_standalone_startup() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid");
        let flags_path = dir.path().join("feature-flags.toml");
        std::fs::write(
            handoff_marker_path(&pid_path),
            r#"{"app_pid":31382,"handoff_token":"secret","socket_path":"/tmp/x.sock","expires_at_epoch_ms":999999}"#,
        )
        .unwrap();

        assert_eq!(
            observe_handoff(&pid_path, &flags_path, None, None, 1000),
            HandoffObservation::None
        );
    }

    #[test]
    fn preempted_standalone_startup_yields_instance_lock_to_app_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid");
        let flags_path = dir.path().join("feature-flags.toml");

        let observed_no_marker = Arc::new(Barrier::new(2));
        let handoff_published = Arc::new(Barrier::new(2));

        let standalone_pid_path = pid_path.clone();
        let standalone_flags_path = flags_path.clone();
        let observed_clone = Arc::clone(&observed_no_marker);
        let published_clone = Arc::clone(&handoff_published);

        let standalone = std::thread::spawn(move || {
            acquire_pid_file_with_handoff_gate_with(
                &standalone_pid_path,
                &standalone_flags_path,
                None,
                None,
                current_epoch_ms,
                AUTHORIZED_LOCK_RETRY_TIMEOUT,
                || {
                    // Signal that standalone finished its initial observation
                    // (seeing no marker), then pause until the app publishes
                    // the handoff marker.
                    observed_clone.wait();
                    published_clone.wait();
                },
            )
        });

        // Wait until standalone has observed "no marker" and paused before lock acquisition.
        observed_no_marker.wait();

        // App now publishes the handoff marker.
        let handoff_guard = HandoffMarkerGuard::acquire(
            &pid_path,
            4242,
            None,
            "app-replacement-token",
            "/tmp/test.sock",
            Duration::from_secs(60),
        )
        .unwrap();

        // Resume standalone AND race the app's authorized replacement engine
        // against it immediately.
        let app_pid_path = pid_path.clone();
        let app_flags_path = flags_path.clone();
        let app_replacement = std::thread::spawn(move || {
            acquire_pid_file_with_handoff_gate_with(
                &app_pid_path,
                &app_flags_path,
                Some("app-replacement-token"),
                Some(4242),
                current_epoch_ms,
                AUTHORIZED_LOCK_RETRY_TIMEOUT,
                || {},
            )
        });

        handoff_published.wait();

        let standalone_outcome = standalone.join().unwrap().expect("standalone should defer cleanly");
        assert!(
            matches!(
                standalone_outcome,
                StartupLockOutcome::DeferredToAppHandoff { app_pid: 4242 }
            ),
            "preempted standalone startup must defer after re-checking marker, got {standalone_outcome:?}"
        );

        let app_outcome = app_replacement.join().unwrap().expect("app replacement must succeed");
        let app_guard = match app_outcome {
            StartupLockOutcome::Acquired(guard) => guard,
            other => panic!("app replacement must own the instance lock, got {other:?}"),
        };
        assert_eq!(app_guard.pid, std::process::id());
        // Verify the app replacement genuinely holds the exclusive instance lock.
        assert!(
            matches!(PidFileGuard::acquire(&pid_path), Err(AcquireError::AlreadyHeld { .. })),
            "app replacement must hold the exclusive instance lock"
        );

        drop(app_guard);
        drop(handoff_guard);
    }

    #[test]
    fn preempted_standalone_rechecks_after_acquire_and_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("engine.pid");
        let flags_path = dir.path().join("feature-flags.toml");

        let observed_no_marker = Arc::new(Barrier::new(2));
        let handoff_published = Arc::new(Barrier::new(2));

        let standalone_pid_path = pid_path.clone();
        let standalone_flags_path = flags_path.clone();
        let observed_clone = Arc::clone(&observed_no_marker);
        let published_clone = Arc::clone(&handoff_published);

        let standalone = std::thread::spawn(move || {
            acquire_pid_file_with_handoff_gate_with(
                &standalone_pid_path,
                &standalone_flags_path,
                None,
                None,
                current_epoch_ms,
                AUTHORIZED_LOCK_RETRY_TIMEOUT,
                || {
                    observed_clone.wait();
                    published_clone.wait();
                },
            )
        });

        observed_no_marker.wait();

        let handoff_guard = HandoffMarkerGuard::acquire(
            &pid_path,
            5150,
            None,
            "deterministic-app-token",
            "/tmp/test.sock",
            Duration::from_secs(60),
        )
        .unwrap();

        // Resume standalone ALONE so it deterministically acquires the lock
        // before the app replacement starts, then releases it on post-acquire re-check.
        handoff_published.wait();

        let standalone_outcome = standalone.join().unwrap().expect("standalone should defer cleanly");
        assert!(
            matches!(
                standalone_outcome,
                StartupLockOutcome::DeferredToAppHandoff { app_pid: 5150 }
            ),
            "standalone must release lock and defer after post-acquire re-check, got {standalone_outcome:?}"
        );
        assert!(
            !pid_path.exists(),
            "dropping deferred PidFileGuard must remove the standalone pid file"
        );

        let app_outcome = acquire_pid_file_with_handoff_gate_with(
            &pid_path,
            &flags_path,
            Some("deterministic-app-token"),
            Some(5150),
            current_epoch_ms,
            AUTHORIZED_LOCK_RETRY_TIMEOUT,
            || {},
        )
        .expect("app replacement must acquire the released instance lock");
        let app_guard = match app_outcome {
            StartupLockOutcome::Acquired(guard) => guard,
            other => panic!("expected app replacement to own lock, got {other:?}"),
        };
        assert_eq!(app_guard.pid, std::process::id());
        drop(app_guard);
        drop(handoff_guard);
    }
}
