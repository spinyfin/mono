//! The composer wait's use of the launcher's own records: a running launcher
//! moves the deadline to its readiness budget, its readiness record counts as
//! composer evidence, and its failure ends the wait at once.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::driver::initial_prompt::{self, LauncherStartup};

fn bounds(composer_ms: u64, launcher_ms: u64) -> StartWaitBounds {
    StartWaitBounds {
        composer: Duration::from_millis(composer_ms),
        launcher: Duration::from_millis(launcher_ms),
        turn: Duration::from_millis(50),
        poll: Duration::from_millis(5),
    }
}

/// A launcher that is running from the start and reports `then` once
/// `after` has passed on the (paused) runtime clock.
fn launcher_reporting(after: Duration, then: LauncherStartup) -> impl FnMut() -> LauncherStartup {
    let started = tokio::time::Instant::now();
    move || {
        if started.elapsed() >= after {
            then
        } else {
            LauncherStartup::Running
        }
    }
}

/// A launcher that reports `states` at their elapsed-time offsets, starting
/// as `NotStarted` before the first offset.
fn launcher_timeline(states: &[(u64, LauncherStartup)]) -> impl FnMut() -> LauncherStartup {
    let started = tokio::time::Instant::now();
    let states = states.to_vec();
    move || {
        states
            .iter()
            .rev()
            .find(|(at_ms, _)| started.elapsed() >= Duration::from_millis(*at_ms))
            .map(|(_, state)| *state)
            .unwrap_or(LauncherStartup::NotStarted)
    }
}

#[tokio::test(start_paused = true)]
async fn a_running_launcher_gets_its_own_budget_past_the_pane_window() {
    let ready = Arc::new(AtomicBool::new(false));
    let started = tokio::time::Instant::now();
    let mut launcher = launcher_reporting(Duration::from_millis(150), LauncherStartup::ComposerReady);
    let seen = Arc::clone(&ready);
    confirm_launched_spawn_started(
        "kiro",
        "exec-slow-start",
        bounds(20, 300),
        || async { false },
        move || {
            let progress = launcher();
            if progress == LauncherStartup::ComposerReady {
                seen.store(true, Ordering::SeqCst);
            }
            progress
        },
        || {
            let ready = Arc::clone(&ready);
            async move { ready.load(Ordering::SeqCst) }
        },
    )
    .await
    .expect("a CLI the launcher saw ready within its budget must confirm");
    assert!(
        started.elapsed() > Duration::from_millis(20),
        "the composer arrived after the pane window; only the launcher budget allowed it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pending_capture_does_not_hide_launcher_running_or_ready() {
    let ready = Arc::new(AtomicBool::new(false));
    let started = tokio::time::Instant::now();
    let mut launcher = launcher_timeline(&[(20, LauncherStartup::Running), (100, LauncherStartup::ComposerReady)]);
    let seen = Arc::clone(&ready);
    confirm_launched_spawn_started(
        "kiro",
        "exec-pending-capture-ready",
        bounds(20, 300),
        std::future::pending::<bool>,
        move || {
            let progress = launcher();
            if progress == LauncherStartup::ComposerReady {
                seen.store(true, Ordering::SeqCst);
            }
            progress
        },
        || {
            let ready = Arc::clone(&ready);
            async move { ready.load(Ordering::SeqCst) }
        },
    )
    .await
    .expect("launcher progress must be observed while the pane capture is pending");
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(100), "{waited:?}");
    assert!(waited < Duration::from_millis(200), "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn a_pending_capture_does_not_hide_launcher_failure() {
    let started = tokio::time::Instant::now();
    let err = confirm_launched_spawn_started(
        "kiro",
        "exec-pending-capture-failed",
        bounds(20, 300),
        std::future::pending::<bool>,
        launcher_timeline(&[(20, LauncherStartup::Running), (100, LauncherStartup::Failed)]),
        || async { false },
    )
    .await
    .expect_err("the launcher failure must end the wait despite the pending capture");
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(100), "{waited:?}");
    assert!(waited < Duration::from_millis(200), "{waited:?}");
    assert!(err.to_string().contains("the launcher reported"), "{err:#}");
    assert!(matches!(
        spawn_confirmation_error(&err),
        Some(SpawnConfirmationError::LauncherReportedNotReady { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_launcher_that_stays_silent_still_fails_once_its_budget_is_spent() {
    let started = tokio::time::Instant::now();
    let err = confirm_launched_spawn_started(
        "kiro",
        "exec-silent-launcher",
        bounds(20, 300),
        || async { false },
        || LauncherStartup::Running,
        || async { false },
    )
    .await
    .expect_err("a launcher that never reports must not hold the spawn forever");
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    assert!(waited < Duration::from_millis(400), "{waited:?}");
    assert!(err.to_string().contains("composer never became ready"), "{err:#}");
    assert!(matches!(
        spawn_confirmation_error(&err),
        Some(SpawnConfirmationError::ComposerNotReady { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_launcher_failure_ends_the_wait_immediately() {
    let started = tokio::time::Instant::now();
    let err = confirm_launched_spawn_started(
        "kiro",
        "exec-refused-menu",
        bounds(20_000, 45_000),
        || async { false },
        launcher_reporting(Duration::from_millis(30), LauncherStartup::Failed),
        || async { false },
    )
    .await
    .expect_err("a launcher failure must fail the spawn");
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "{:?}",
        started.elapsed()
    );
    assert!(err.to_string().contains("the launcher reported"), "{err:#}");
    assert!(matches!(
        spawn_confirmation_error(&err),
        Some(SpawnConfirmationError::LauncherReportedNotReady { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn driver_chrome_outranks_a_launcher_failure() {
    // The CLI drew its composer, then the launcher failed: the later waits
    // report what happened to the brief, not a CLI that never started.
    confirm_launched_spawn_started(
        "claude",
        "exec-chrome-then-failure",
        bounds(20, 300),
        || async { true },
        || LauncherStartup::Failed,
        || async { true },
    )
    .await
    .expect("chrome satisfies readiness and the turn started");
}

#[tokio::test(start_paused = true)]
async fn without_a_launcher_record_the_pane_window_still_applies() {
    let started = tokio::time::Instant::now();
    let err = confirm_launched_spawn_started(
        "kiro",
        "exec-doomed-launch",
        bounds(20, 300),
        || async { false },
        || LauncherStartup::NotStarted,
        || async { false },
    )
    .await
    .expect_err("a pane whose launcher never ran must fail");
    assert!(started.elapsed() < Duration::from_millis(50), "{:?}", started.elapsed());
    assert!(matches!(
        spawn_confirmation_error(&err),
        Some(SpawnConfirmationError::ComposerNotReady { .. })
    ));
}

/// A stand-in `kiro-cli`: shows Kiro's startup screen for `delay` seconds,
/// then its composer, takes the bracketed paste, and records the turn on
/// Return. With `--v3-menu` it shows kiro-cli's agent-version menu instead
/// and records any input it receives.
const SLOW_KIRO_STUB: &str = r#"
import os, sys, time, tty
from pathlib import Path
record, delay = Path(sys.argv[1]), float(sys.argv[2])
tty.setraw(0)
os.write(1, b"\x1b[?2004h\r\n\xe2\x80\xa2 Initializing...\r\n")
if len(sys.argv) > 3:
    os.write(1, "Kiro CLI 3.0 is here. The new V3 agent brings workflows, simplified permissions,\r\n"
                "cloud sessions, sandbox, specs, and more. Learn more:\r\nhttps://kiro.dev/docs/cli/v3/\r\n\r\n"
                "V2 no longer receives new features and will be removed in January.\r\n\r\n"
                "\u276f Continue with V3\r\n  Stay on V2, remind me later\r\n  Stay on V2, don't ask again".encode())
    while True:
        data = os.read(0, 4096)
        if data:
            (record / "menu-input").write_bytes(data)
time.sleep(delay)
os.write(1, "\x1b[2J\x1b[H\r\nboss-worker \u00b7 claude-sonnet-5.5 \u00b7 low \u00b7 0%\r\n"
            "\u203a  ask a question or describe a task \u21b5\r\n".encode())
data = b""
while not data.endswith(b"\x1b[201~"):
    data += os.read(0, 4096)
os.write(1, "\r\n\u203a pasted brief".encode())
while b"\r" not in data[data.index(b"\x1b[201~"):]:
    data += os.read(0, 4096)
(record / "turn_started").write_text("")
os.write(1, b"\r\nKiro is working\r\n")
time.sleep(0.5)
"#;

/// Provision a Kiro launcher in a fresh delivery home and start it over the
/// stand-in CLI. The pre-brief gate is configured with no steps, so the
/// launcher records `composer_ready`, then pastes and submits the brief.
fn start_kiro_launcher(root: &Path, delay: Duration, v3_menu: bool) -> (PathBuf, std::process::Child) {
    let home = root.to_path_buf();
    initial_prompt::provision(&home, &home, "private brief", &crate::driver::KiroDriver::default()).unwrap();
    std::fs::write(home.join("pre-brief-gate.json"), "{}").unwrap();
    std::fs::write(home.join("kiro-stub.py"), SLOW_KIRO_STUB).unwrap();
    let mut command = std::process::Command::new("python3");
    command
        .arg("-I")
        .arg(home.join("initial-prompt.py"))
        .arg("python3")
        .arg(home.join("kiro-stub.py"))
        .arg(&home)
        .arg(delay.as_secs_f64().to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if v3_menu {
        command.arg("--v3-menu");
    }
    let child = command.spawn().expect("python3 must start the launcher");
    (home, child)
}

/// The pane window in the tests below, standing in for
/// [`COMPOSER_READY_TIMEOUT`]. Every stand-in CLI takes longer than this to
/// draw its composer.
const PANE_WINDOW: Duration = Duration::from_secs(4);

/// Five Kiro spawns start together and each CLI takes longer than the pane
/// window to draw its composer (staggered, as when they contend for the
/// host). The pane capture never sees the composer, so the launcher's own
/// record is the only readiness evidence. All five must confirm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_concurrent_slow_kiro_starts_all_confirm() {
    let roots: Vec<_> = (0..5).map(|_| tempfile::TempDir::new().unwrap()).collect();
    let mut launchers = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let delay = PANE_WINDOW + Duration::from_millis(500 + 500 * index as u64);
        launchers.push(start_kiro_launcher(root.path(), delay, false));
    }
    let mut waits = tokio::task::JoinSet::new();
    for (index, (home, _)) in launchers.iter().enumerate() {
        let home = home.clone();
        waits.spawn(async move {
            let started = tokio::time::Instant::now();
            let result = confirm_launched_spawn_started(
                "kiro",
                &format!("exec-concurrent-{index}"),
                StartWaitBounds {
                    composer: PANE_WINDOW,
                    launcher: LAUNCHER_READY_TIMEOUT,
                    turn: Duration::from_secs(30),
                    poll: SPAWN_CONFIRM_POLL,
                },
                || async { false },
                || initial_prompt::launcher_startup(&home),
                || {
                    let marker = home.join("turn_started");
                    async move { marker.exists() }
                },
            )
            .await;
            (index, started.elapsed(), result)
        });
    }
    let mut confirmed = 0;
    while let Some(joined) = waits.join_next().await {
        let (index, waited, result) = joined.unwrap();
        result.unwrap_or_else(|err| panic!("spawn {index} failed after {waited:?}: {err:#}"));
        assert!(
            waited > PANE_WINDOW,
            "spawn {index} confirmed inside the pane window ({waited:?})"
        );
        confirmed += 1;
    }
    assert_eq!(confirmed, 5);
    for (home, mut child) in launchers {
        let status = child.wait().unwrap();
        assert!(status.success(), "{status:?}");
        assert!(initial_prompt::delivered_marker_present(&home));
    }
}

/// kiro-cli's agent-version menu fails the spawn as soon as the launcher
/// sees it, names the prompt, and never receives a keystroke.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kiro_v3_menu_fails_the_spawn_at_once_and_is_never_answered() {
    let root = tempfile::TempDir::new().unwrap();
    let (home, mut child) = start_kiro_launcher(root.path(), Duration::ZERO, true);
    let started = tokio::time::Instant::now();
    let err = confirm_launched_spawn_started(
        "kiro",
        "exec-v3-menu",
        StartWaitBounds {
            composer: PANE_WINDOW,
            launcher: LAUNCHER_READY_TIMEOUT,
            turn: Duration::from_secs(30),
            poll: SPAWN_CONFIRM_POLL,
        },
        || async { false },
        || initial_prompt::launcher_startup(&home),
        || async { false },
    )
    .await
    .expect_err("the menu must fail the spawn");
    assert!(started.elapsed() < PANE_WINDOW, "{:?}", started.elapsed());
    assert!(matches!(
        spawn_confirmation_error(&err),
        Some(SpawnConfirmationError::LauncherReportedNotReady { .. })
    ));
    assert_eq!(
        initial_prompt::blocking_dialog_marker(&home).as_deref(),
        Some(crate::driver::kiro::V3_LAUNCH_PROMPT_MARKER)
    );
    let diagnostics = initial_prompt::startup_failure_diagnostics(&home).unwrap();
    assert!(diagnostics.contains("which agent version"), "{diagnostics}");
    assert_eq!(
        child.wait().unwrap().code(),
        Some(initial_prompt::BRIEF_NOT_DELIVERED_EXIT)
    );
    assert!(!home.join("menu-input").exists(), "the menu received input");
}
