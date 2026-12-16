//! Initial-brief admission through the real launcher and Boss's
//! `UserPromptSubmit` hook, against a stand-in CLI that edits the paste the
//! way kiro-cli's composer does.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

use super::home::KiroRuntimeState;
use super::tests::{KiroTestFixture, execute_spawn_plan};
use super::{KIRO_SONNET_MODEL, KiroDriver};
use crate::{AgentDriver, SpawnRequest, WorkerKind, initial_prompt};

struct Launch {
    output: Output,
    runtime: KiroRuntimeState,
    delivery_home: std::path::PathBuf,
}

async fn prepare_launch(fx: &KiroTestFixture, run_id: &str, brief: &str) -> (crate::SpawnPlan, KiroRuntimeState) {
    let driver = KiroDriver::default();
    let state = driver
        .provision_workspace(&fx.workspace, brief, run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(run_id, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let plan = driver.spawn_invocation(
        SpawnRequest::builder()
            .model(KIRO_SONNET_MODEL)
            .effort("low")
            .non_opus_auto_mode(false)
            .run_id(run_id)
            .build(),
    );
    fs::write(
        driver.agent_rules_destination(&fx.workspace, run_id),
        "# Boss worker rules\n",
    )
    .unwrap();
    driver.attest_worker_rules(run_id).unwrap();
    (plan, runtime)
}

async fn launch(fx: &KiroTestFixture, run_id: &str, brief: &str) -> Launch {
    let (plan, runtime) = prepare_launch(fx, run_id, brief).await;
    let driver = KiroDriver::default();
    let output = execute_spawn_plan(&plan, &fx.workspace, &[]);
    Launch {
        output,
        runtime,
        delivery_home: driver.delivery_home(&fx.workspace, run_id),
    }
}

#[tokio::test]
async fn brief_with_crlf_tabs_and_colour_codes_is_admitted_and_starts_the_first_turn() {
    // A revision brief quoting a CRLF, tab-indented, coloured CI log. The
    // composer rewrites all three before the prompt hook sees the text.
    let fx = KiroTestFixture::new(Some("composer_rewrites"), true);
    let brief = "Revision brief\r\nCI log:\r\n\t\u{1b}[1;31mFAILED\u{1b}[0m //tools:foo\r\n";
    let launch = launch(&fx, "run-brief-composer-rewrites", brief).await;

    assert!(
        launch.output.status.success(),
        "exit {:?}\nstderr: {}",
        launch.output.status.code(),
        String::from_utf8_lossy(&launch.output.stderr)
    );
    assert!(initial_prompt::delivered_marker_present(&launch.delivery_home));
    let delivered = fs::read_to_string(launch.runtime.tmp_dir.join("delivered-prompts.txt")).unwrap();
    assert!(
        delivered.contains("Revision brief\nCI log:\n  FAILED //tools:foo"),
        "{delivered:?}"
    );
}

#[tokio::test]
async fn rejected_brief_reports_the_prompt_hook_reason_in_the_launch_failure() {
    // The composer edits the brief in a way Boss cannot anticipate, so the
    // hook is right to refuse it. The launch must fail with the hook's own
    // reason, not a first-turn timeout or Kiro's "See the hook output".
    let fx = KiroTestFixture::new(Some("edits_prompt"), true);
    let brief = "PRIVATE_REJECTED_BRIEF_SENTINEL_5530";
    let launch = launch(&fx, "run-brief-rejected", brief).await;

    let stderr = String::from_utf8_lossy(&launch.output.stderr);
    assert_eq!(launch.output.status.code(), Some(1), "stderr: {stderr}");
    assert!(initial_prompt::delivered_marker_present(&launch.delivery_home));
    let expected = "Boss's UserPromptSubmit hook rejected the initial brief: \
                    prompt digest was not admitted at a confirmed turn boundary (received ";
    assert!(stderr.contains(expected), "stderr: {stderr}");
    assert!(!stderr.contains("timed out"), "stderr: {stderr}");

    // The runner attaches these diagnostics to the execution's error.
    let diagnostics = initial_prompt::startup_failure_diagnostics(&launch.delivery_home).unwrap();
    assert!(diagnostics.contains(expected), "{diagnostics}");
    assert!(
        !diagnostics.contains(brief),
        "rejection must not record prompt text: {diagnostics}"
    );
    assert!(!launch.runtime.tmp_dir.join("delivered-prompts.txt").exists());
}

#[tokio::test]
async fn damaged_admission_state_reports_the_hook_exception_without_prompt_text() {
    for (mode, error_type) in [
        ("corrupt_admission", "JSONDecodeError"),
        ("remove_admission", "FileNotFoundError"),
    ] {
        let fx = KiroTestFixture::new(Some(mode), true);
        let brief = "PRIVATE_DAMAGED_ADMISSION_BRIEF_SENTINEL";
        let launch = launch(&fx, mode, brief).await;
        let stderr = String::from_utf8_lossy(&launch.output.stderr);
        assert_eq!(launch.output.status.code(), Some(1), "{stderr}");
        let diagnostics = initial_prompt::startup_failure_diagnostics(&launch.delivery_home).unwrap();
        let artifact = launch.runtime.control_dir.join("prompt-rejection.json");
        let reason = fs::read_to_string(&artifact).unwrap();
        assert_eq!(fs::metadata(&artifact).unwrap().permissions().mode() & 0o777, 0o600);
        for text in [&*stderr, &diagnostics, &reason] {
            assert!(text.contains(error_type), "{text}");
            assert!(!text.contains(brief), "{text}");
            assert!(!text.contains("timed out"), "{text}");
        }
        assert!(!launch.runtime.tmp_dir.join("delivered-prompts.txt").exists());
    }
}

// The real launcher needs an outer tty to relay later pane input.
// Rust reserves the permit before publishing the payload for this writer.
// When the child begins exiting, the kernel closes its slave PTY descriptors
// (producing EIO on Linux or EOF on macOS) before marking the process reapable;
// keep waiting on `proc.wait` for the remainder of the deadline instead of
// treating slave hangup as an unfinished turn.
const LATER_PANE_PTY_RUNNER: &str = r#"
import errno, os, pathlib, pty, select, signal, subprocess, sys, time


def write_all(fd, data):
    view = memoryview(data)
    while view:
        view = view[os.write(fd, view):]


master, slave = pty.openpty()
proc = subprocess.Popen(["/bin/sh", "-c", sys.argv[1]],
                        stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
os.close(slave)
payload = pathlib.Path(sys.argv[2])
timeout_sec = float(sys.argv[3]) if len(sys.argv) > 3 else 60.0
sent = False
master_open = True
try:
    deadline = time.monotonic() + timeout_sec
    while proc.poll() is None and time.monotonic() < deadline:
        if master_open:
            if select.select([master], [], [], 0.05)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError as exc:
                    if exc.errno != errno.EIO:
                        raise
                    chunk = b""
                if not chunk:
                    master_open = False
                else:
                    write_all(1, chunk)
            if not sent and master_open and payload.exists():
                try:
                    write_all(master, b"\x1b[200~" + payload.read_bytes() + b"\x1b[201~")
                    time.sleep(0.1)
                    write_all(master, b"\r")
                    sent = True
                except OSError as exc:
                    if exc.errno != errno.EIO:
                        raise
                    master_open = False
        else:
            remaining = max(0.0, deadline - time.monotonic())
            try:
                proc.wait(timeout=remaining)
            except subprocess.TimeoutExpired:
                break
    if master_open and proc.poll() is not None:
        while select.select([master], [], [], 0)[0]:
            try:
                chunk = os.read(master, 65536)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                break
            if not chunk:
                break
            write_all(1, chunk)
    if proc.poll() is None:
        raise RuntimeError("later pane turn did not finish")
    sys.exit(proc.returncode)
finally:
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            proc.kill()
    proc.wait()
    os.close(master)
"#;

#[tokio::test]
async fn later_pane_message_is_admitted_after_composer_rewrites() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let fx = KiroTestFixture::new(Some("composer_rewrites"), true);
    let run_id = "run-later-composer-rewrites";
    let (plan, runtime) = prepare_launch(&fx, run_id, "Initial brief").await;
    let driver = KiroDriver::default();
    let control = driver.boundary_control(run_id).unwrap();
    let payload_path = runtime.tmp_dir.join("later-pane-text");
    let mut script = String::new();
    for directive in &plan.env {
        script.push_str(&crate::render_env_directive(directive));
    }
    script.push_str(&plan.command);
    let mut child = Command::new("python3")
        .args(["-c", LATER_PANE_PTY_RUNNER, &script])
        .arg(&payload_path)
        .env("BOSS_TEST_LATER_TURN", "1")
        .current_dir(&fx.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while !control.input_ready().unwrap_or(false) && Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !control.input_ready().unwrap_or(false) {
        child.kill().ok();
        let output = child.wait_with_output().unwrap();
        panic!("first turn did not settle: {output:?}");
    }
    let text = driver.prepare_pane_text("Review follow-up\r\n\t\u{1b}[31mFAILED\u{1b}[0m //tools:foo\r\n");
    control.authorize_input(&text).unwrap();
    // Publish atomically so the tty writer never reads a partial payload.
    let staging = payload_path.with_extension("tmp");
    fs::write(&staging, text.as_bytes()).unwrap();
    fs::rename(staging, &payload_path).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let delivered = fs::read_to_string(runtime.tmp_dir.join("delivered-prompts.txt")).unwrap();
    assert_eq!(
        delivered,
        "Initial brief\n---PROMPT---\nReview follow-up\n  FAILED //tools:foo\n\n---PROMPT---\n"
    );
    assert!(
        control.input_ready().unwrap(),
        "later-turn permit must be consumed and its turn settled"
    );
}

#[test]
fn later_pane_pty_runner_waits_for_exit_after_pty_hangup_and_enforces_deadline() {
    use std::process::{Command, Stdio};

    let temp = tempfile::tempdir().unwrap();
    let absent_payload = temp.path().join("no-payload");

    // `exec` guarantees python3 owns the only slave PTY fds: closing 0/1/2
    // triggers EIO on Linux (EOF on macOS) while the child is still alive,
    // deterministically exposing the kernel teardown window before reap.
    let close_then_exit = "exec python3 -c 'import os, time; os.write(1, b\"ACK\\n\"); \
        [os.close(fd) for fd in (0, 1, 2)]; time.sleep(0.15)'";
    let ok_output = Command::new("python3")
        .args(["-c", LATER_PANE_PTY_RUNNER, close_then_exit])
        .arg(&absent_payload)
        .arg("5")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(ok_output.status.success(), "{ok_output:?}");
    assert!(
        String::from_utf8_lossy(&ok_output.stdout).contains("ACK"),
        "{ok_output:?}"
    );

    // A non-zero exit after slave hangup must preserve the child's exit code
    // rather than failing as a timeout.
    let close_then_fail = "exec python3 -c 'import os, sys, time; \
        [os.close(fd) for fd in (0, 1, 2)]; time.sleep(0.15); sys.exit(7)'";
    let fail_output = Command::new("python3")
        .args(["-c", LATER_PANE_PTY_RUNNER, close_then_fail])
        .arg(&absent_payload)
        .arg("5")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(fail_output.status.code(), Some(7), "{fail_output:?}");

    // Child closes all slave PTY fds and hangs past the deadline: runner must
    // still fail with the same timeout error and terminate the child group.
    let close_then_hang = "exec python3 -c 'import os, time; \
        [os.close(fd) for fd in (0, 1, 2)]; time.sleep(30)'";
    let timeout_output = Command::new("python3")
        .args(["-c", LATER_PANE_PTY_RUNNER, close_then_hang])
        .arg(&absent_payload)
        .arg("0.5")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!timeout_output.status.success(), "{timeout_output:?}");
    assert!(
        String::from_utf8_lossy(&timeout_output.stderr).contains("later pane turn did not finish"),
        "{timeout_output:?}"
    );
}
