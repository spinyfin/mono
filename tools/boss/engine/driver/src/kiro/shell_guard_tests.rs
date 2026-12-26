//! Exercise the installed shell hook, including failures before authorization.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::KiroDriver;
use super::home::KiroRuntimeState;
use super::profile::{KIRO_SHELL_GUARD_DEADLINE_SECS, parse_and_validate_agent_profile_with_permission};
use super::tests::KiroTestFixture;
use crate::{AgentDriver, WorkerKind};

const TEST_GUARD_DEADLINE_SECS: f64 = 0.6;
const TEST_START_TIMEOUT: Duration = Duration::from_secs(15);
const ADAPTER_DEADLINE_DENY_MESSAGE: &str = "Boss shell authorization failed (TimeoutExpired)";

fn deadline_command(control_dir: &Path, input: &crate::PermissionInput, ready_file: &Path) -> String {
    // Load the installed, attested adapter unchanged, then shorten only the
    // parent supervisor's deadline and hold its countdown until the test
    // confirms the guard has started (and, for the detached test, that the
    // child has escaped). Its child still executes the real guard chain, and
    // the normal installed-hook test uses production timing.
    let ready_file_json = serde_json::to_string(ready_file).unwrap();
    let harness = format!(
        concat!(
            "import os, runpy, subprocess, sys, time\n",
            "path = sys.argv.pop(1)\n",
            "sys.argv[0] = path\n",
            "ready_file = {ready_file_json}\n",
            "real_communicate = subprocess.Popen.communicate\n",
            "def gated_communicate(self, input=None, timeout=None):\n",
            "    subprocess.Popen.communicate = real_communicate\n",
            "    safety_deadline = time.monotonic() + 30.0\n",
            "    while not os.path.exists(ready_file) and self.poll() is None and time.monotonic() < safety_deadline:\n",
            "        time.sleep(0.005)\n",
            "    return real_communicate(self, input=input, timeout=timeout)\n",
            "subprocess.Popen.communicate = gated_communicate\n",
            "main = runpy.run_path(path)['main']\n",
            "main.__globals__['KIRO_SHELL_GUARD_DEADLINE_SECS'] = {deadline_secs}\n",
            "main()\n",
        ),
        ready_file_json = ready_file_json,
        deadline_secs = TEST_GUARD_DEADLINE_SECS,
    );
    let command = super::permissions::pre_tool_use_deny_only_command(control_dir, input);
    let invocation = "python3 -I ";
    assert_eq!(command.matches(invocation).count(), 1, "{command}");
    command.replacen(
        invocation,
        &format!("python3 -I -c {} ", boss_ssh_transport::shell_quote(&harness)),
        1,
    )
}

fn format_deadline_diag(
    test_name: &str,
    elapsed: Duration,
    started_file: &Path,
    pid_file: Option<&Path>,
    connected: bool,
    reason: &str,
    result: Option<&Output>,
) -> String {
    let guard_started = started_file.exists();
    let pid_file_present = pid_file.is_some_and(Path::exists);
    let (exit_status, stderr) = match result {
        Some(output) => {
            let status = output
                .status
                .code()
                .map_or_else(|| format!("{:?}", output.status), |code| code.to_string());
            (status, String::from_utf8_lossy(&output.stderr).into_owned())
        }
        None => ("unfinished".to_owned(), "<unfinished>".to_owned()),
    };
    format!(
        "SHELL_GUARD_DEADLINE_DIAG test={test_name} elapsed_ms={} guard_started={guard_started} pid_file={pid_file_present} connected={connected} reason={reason:?} exit_status={exit_status} stderr={stderr:?}",
        elapsed.as_millis()
    )
}

fn fail_with_diag(
    test_name: &str,
    started_at: Instant,
    started_file: &Path,
    pid_file: Option<&Path>,
    connected: bool,
    reason: &str,
    result: Option<&Output>,
) -> ! {
    let diag = format_deadline_diag(
        test_name,
        started_at.elapsed(),
        started_file,
        pid_file,
        connected,
        reason,
        result,
    );
    eprintln!("{diag}");
    panic!("{diag}");
}

enum GuardSocket {
    Listening(UnixListener),
    Connected(UnixStream),
    Closed,
}

struct GuardTestCleanup {
    ready_file: PathBuf,
    pid_file: Option<PathBuf>,
    socket: GuardSocket,
    escaped_pid: Option<i32>,
    invoke_handle: Option<JoinHandle<std::io::Result<Output>>>,
}

impl GuardTestCleanup {
    fn new(ready_file: PathBuf, pid_file: Option<PathBuf>, listener: UnixListener) -> Self {
        Self {
            ready_file,
            pid_file,
            socket: GuardSocket::Listening(listener),
            escaped_pid: None,
            invoke_handle: None,
        }
    }

    fn release_deadline(&self) {
        let _ = fs::write(&self.ready_file, "1");
    }

    /// A supervisor that hangs or cannot run is returned as an error, never
    /// a panic, so callers can report it on the diagnostic line.
    fn join_invoke(&mut self) -> Result<Output, String> {
        let handle = self.invoke_handle.take().ok_or("invoke thread already joined")?;
        match handle.join() {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(payload) => {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                Err(format!("thread panicked: {message}"))
            }
        }
    }

    fn invoke_finished(&self) -> bool {
        self.invoke_handle.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// The reason and output to report for a failure, including the invoke
    /// error when the invoke thread has already failed.
    fn finish_for_diag(&mut self, reason: &str) -> (String, Option<Output>) {
        if !self.invoke_finished() {
            return (reason.to_owned(), None);
        }
        match self.join_invoke() {
            Ok(output) => (reason.to_owned(), Some(output)),
            Err(error) => (format!("{reason}; invoke failed: {error}"), None),
        }
    }

    fn connected_stream_mut(&mut self) -> &mut UnixStream {
        match &mut self.socket {
            GuardSocket::Connected(stream) => stream,
            _ => panic!("guard stream active"),
        }
    }
}

impl Drop for GuardTestCleanup {
    fn drop(&mut self) {
        // Close the control socket first so a child waiting in select() exits
        // immediately and a child that escapes later fails to connect and exits.
        self.socket = GuardSocket::Closed;
        self.release_deadline();
        if let Some(pid) = self.escaped_pid.take() {
            // The escaped child called os.setsid(), so its group id is its pid.
            boss_command_runner::kill_process_group(pid as u32);
        } else if let Some(pid_file) = &self.pid_file
            && let Ok(text) = fs::read_to_string(pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            boss_command_runner::kill_process_group(pid);
        }
        if let Some(handle) = self.invoke_handle.take() {
            let _ = handle.join();
        }
    }
}

fn accept_guard_connection(
    test_name: &str,
    started_at: Instant,
    started_file: &Path,
    pid_file: Option<&Path>,
    cleanup: &mut GuardTestCleanup,
) -> UnixStream {
    let start_deadline = Instant::now() + TEST_START_TIMEOUT;
    loop {
        let accepted = match &cleanup.socket {
            GuardSocket::Listening(listener) => listener.accept(),
            _ => panic!("guard listener active"),
        };
        match accepted {
            Ok((conn, _)) => {
                // macOS inherits O_NONBLOCK from the listener; switch back to
                // blocking so read_exact/read_line respect set_read_timeout.
                conn.set_nonblocking(false).unwrap();
                return conn;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let reason = if cleanup.invoke_finished() {
                    "guard exited before connecting"
                } else if Instant::now() >= start_deadline {
                    "timed out waiting for guard connection"
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let (reason, output) = cleanup.finish_for_diag(reason);
                fail_with_diag(
                    test_name,
                    started_at,
                    started_file,
                    pid_file,
                    false,
                    &reason,
                    output.as_ref(),
                );
            }
            Err(error) => {
                let (reason, output) = cleanup.finish_for_diag(&format!("accept failed: {error}"));
                fail_with_diag(
                    test_name,
                    started_at,
                    started_file,
                    pid_file,
                    false,
                    &reason,
                    output.as_ref(),
                );
            }
        }
    }
}

fn invoke(command: &str, workspace: &Path, shell: &str) -> Output {
    try_invoke(command, workspace, shell).unwrap()
}

fn try_invoke(command: &str, workspace: &Path, shell: &str) -> std::io::Result<Output> {
    let payload = json!({
        "session_id": "shell-guard-test", "hook_event_name": "PreToolUse",
        "cwd": workspace, "tool_name": "execute_bash",
        "tool_input": {"command": shell, "run_in_background": false},
    });
    let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    writer.write_all(payload.to_string().as_bytes()).unwrap();
    drop(writer);
    let fd: std::os::fd::OwnedFd = reader.into();
    boss_command_runner::output_blocking_timeout_in_group(
        Command::new("/bin/sh")
            .args(["-c", command])
            .stdin(Stdio::from(fd))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        Duration::from_secs(KIRO_SHELL_GUARD_DEADLINE_SECS + 15),
        |_| {},
    )
}

#[tokio::test]
async fn installed_shell_guard_allows_quoted_search_and_denies_policy_and_adapter_failures() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "shell-guard-test";
    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    let input = fx.permission_input(run_id, WorkerKind::Standard, false);
    driver.write_permission_config(&input, &fx.workspace).await.unwrap();
    let profile: Value =
        serde_json::from_slice(&fs::read(runtime.kiro_home.join("agents/boss-worker.json")).unwrap()).unwrap();
    let hook = profile["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["trigger"] == "PreToolUse")
        .unwrap();
    let command = hook["action"]["command"].as_str().unwrap();
    let search = r#"rg -n "live\[" tools/boss/app-macos -g '*.swift'"#;
    let allowed = invoke(command, &fx.workspace, search);
    assert!(allowed.status.success(), "{}", String::from_utf8_lossy(&allowed.stderr));
    assert!(allowed.stdout.is_empty());
    let denied = invoke(command, &fx.workspace, "sudo -n true");
    assert_eq!(denied.status.code(), Some(2));
    let denied_stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(denied_stderr.contains("DENY"));
    assert_eq!(
        denied_stderr.matches("DENY:").count(),
        1,
        "a policy denial must not also emit a fail-closed infrastructure line: {denied_stderr}"
    );

    // Native allow is never valid without the exact mandatory, non-expiring
    // shell hook. The adapter itself bounds the complete authorization chain.
    let perm = super::permissions::permission_command(&runtime.control_dir, &input);
    for change in ["missing", "matcher", "timeout", "command"] {
        let mut bad = profile.clone();
        let hooks = bad["hooks"].as_array_mut().unwrap();
        let index = hooks.iter().position(|h| h["trigger"] == "PreToolUse").unwrap();
        match change {
            "missing" => {
                hooks.remove(index);
            }
            "matcher" => hooks[index]["matcher"] = json!("^some_other_tool$"),
            "timeout" => hooks[index]["timeout"] = json!(30),
            _ => hooks[index]["action"]["command"] = json!("true"),
        }
        assert!(
            parse_and_validate_agent_profile_with_permission(
                &bad.to_string(),
                Some(&runtime.control_dir.join("kiro-hook.py")),
                Some(&perm),
            )
            .is_err(),
            "accepted {change} shell guard"
        );
    }

    // A missing interpreter/script or a Python syntax error must become exit 2,
    // not Kiro's informational exit 1/127 that would permit the shell operation.
    let adapter = runtime.control_dir.join("kiro-permission-adapter.py");
    fs::write(&adapter, "this is not valid python syntax!\n").unwrap();
    assert_eq!(invoke(command, &fx.workspace, search).status.code(), Some(2));
    fs::remove_file(&adapter).unwrap();
    assert_eq!(invoke(command, &fx.workspace, search).status.code(), Some(2));
}

#[tokio::test]
async fn shell_guard_deadline_denies_a_stalled_policy_guard() {
    let test_name = "shell_guard_deadline_denies_a_stalled_policy_guard";
    let started_at = Instant::now();
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "shell-deadline-test";
    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    let guard = fx._temp.path().join("guard.py");
    fs::write(&guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let mut input = fx.permission_input(run_id, WorkerKind::Standard, false);
    input.path_guard_script = Some(guard.clone());
    driver.write_permission_config(&input, &fx.workspace).await.unwrap();
    let socket = fx._temp.path().join("guard.sock");
    let started_file = fx._temp.path().join("guard.started");
    let ready_file = fx._temp.path().join("guard.ready");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    // The guard runs in its own session, out of reach of the outer timeout's
    // group kill, so it waits on the control socket and exits when that closes.
    fs::write(
        &guard,
        format!(
            "import select, socket\nfrom pathlib import Path\n\
             Path({}).write_text('1')\n\
             s = socket.socket(socket.AF_UNIX)\n\
             s.connect({})\n\
             s.sendall(b'started')\n\
             select.select([s], [], [], 60)\n",
            serde_json::to_string(&started_file).unwrap(),
            serde_json::to_string(&socket).unwrap(),
        ),
    )
    .unwrap();
    let command = deadline_command(&runtime.control_dir, &input, &ready_file);
    let workspace = fx.workspace.clone();
    let mut cleanup = GuardTestCleanup::new(ready_file, None, listener);
    cleanup.invoke_handle = Some(std::thread::spawn(move || try_invoke(&command, &workspace, "pwd")));
    let mut stream = accept_guard_connection(test_name, started_at, &started_file, None, &mut cleanup);
    stream.set_read_timeout(Some(TEST_START_TIMEOUT)).unwrap();
    let mut started = [0; 7];
    if let Err(error) = stream.read_exact(&mut started) {
        let (reason, output) = cleanup.finish_for_diag(&format!("stalled guard did not send started: {error}"));
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            None,
            true,
            &reason,
            output.as_ref(),
        );
    }
    if &started != b"started" {
        let (reason, output) = cleanup.finish_for_diag(&format!("unexpected started bytes: {started:?}"));
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            None,
            true,
            &reason,
            output.as_ref(),
        );
    }
    stream.set_nonblocking(true).unwrap();
    cleanup.socket = GuardSocket::Connected(stream);
    // Start the real adapter deadline only after the guard has reported started.
    cleanup.release_deadline();
    let result = match cleanup.join_invoke() {
        Ok(output) => output,
        Err(error) => fail_with_diag(test_name, started_at, &started_file, None, true, &error, None),
    };
    let stderr = String::from_utf8_lossy(&result.stderr);
    if result.status.code() != Some(2) || !stderr.contains("DENY") || !stderr.contains("TimeoutExpired") {
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            None,
            true,
            "unexpected exit status or missing DENY/TimeoutExpired",
            Some(&result),
        );
    }
    if !stderr.contains(ADAPTER_DEADLINE_DENY_MESSAGE) {
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            None,
            true,
            "denied by a different path than the adapter complete-chain deadline",
            Some(&result),
        );
    }
    // EOF proves the guard has exited, even before init reaps its process.
    let stream = cleanup.connected_stream_mut();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match stream.read(&mut [0]) {
            Ok(0) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => fail_with_diag(
                test_name,
                started_at,
                &started_file,
                None,
                true,
                &format!("deadline left the guard running: {other:?}"),
                Some(&result),
            ),
        }
    }
}

#[tokio::test]
async fn shell_guard_deadline_denies_when_detached_descendant_retains_output_pipes() {
    let test_name = "shell_guard_deadline_denies_when_detached_descendant_retains_output_pipes";
    let started_at = Instant::now();
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "shell-detached-test";
    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    let guard = fx._temp.path().join("guard.py");
    fs::write(&guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let mut input = fx.permission_input(run_id, WorkerKind::Standard, false);
    input.path_guard_script = Some(guard.clone());
    driver.write_permission_config(&input, &fx.workspace).await.unwrap();
    let started_file = fx._temp.path().join("detached.started");
    let pid_file = fx._temp.path().join("detached.pid");
    let ready_file = fx._temp.path().join("detached.ready");
    let socket = fx._temp.path().join("detached.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let pid_file_tmp = fx._temp.path().join("detached.pid.tmp");
    fs::write(
        &guard,
        format!(
            concat!(
                "import os, select, socket\n",
                "from pathlib import Path\n",
                "Path({}).write_text('1')\n",
                "child = os.fork()\n",
                "if child == 0:\n",
                "    os.setsid()\n",
                "    pid_text = str(os.getpid())\n",
                "    Path({}).write_text(pid_text)\n",
                "    os.replace({}, {})\n",
                "    try:\n",
                "        s = socket.socket(socket.AF_UNIX)\n",
                "        s.connect({})\n",
                "        s.sendall((pid_text + '\\n').encode())\n",
                "        select.select([s], [], [], 60)\n",
                "    except OSError:\n",
                "        pass\n",
                "    os._exit(0)\n",
                "else:\n",
                "    os.waitpid(child, 0)\n",
            ),
            serde_json::to_string(&started_file).unwrap(),
            serde_json::to_string(&pid_file_tmp).unwrap(),
            serde_json::to_string(&pid_file_tmp).unwrap(),
            serde_json::to_string(&pid_file).unwrap(),
            serde_json::to_string(&socket).unwrap(),
        ),
    )
    .unwrap();
    let command = deadline_command(&runtime.control_dir, &input, &ready_file);
    let workspace = fx.workspace.clone();
    let mut cleanup = GuardTestCleanup::new(ready_file, Some(pid_file.clone()), listener);
    cleanup.invoke_handle = Some(std::thread::spawn(move || try_invoke(&command, &workspace, "pwd")));
    let stream = accept_guard_connection(test_name, started_at, &started_file, Some(&pid_file), &mut cleanup);
    stream.set_read_timeout(Some(TEST_START_TIMEOUT)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut pid_line = String::new();
    if let Err(error) = reader.read_line(&mut pid_line) {
        let (reason, output) = cleanup.finish_for_diag(&format!("detached child did not report pid: {error}"));
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            Some(&pid_file),
            true,
            &reason,
            output.as_ref(),
        );
    }
    let pid: i32 = match pid_line.trim().parse() {
        Ok(pid) => pid,
        Err(error) => {
            let (reason, output) =
                cleanup.finish_for_diag(&format!("detached child sent invalid pid {pid_line:?}: {error}"));
            fail_with_diag(
                test_name,
                started_at,
                &started_file,
                Some(&pid_file),
                true,
                &reason,
                output.as_ref(),
            );
        }
    };
    cleanup.escaped_pid = Some(pid);
    cleanup.socket = GuardSocket::Connected(reader.into_inner());
    // Start the real adapter deadline only after the detached child has escaped.
    cleanup.release_deadline();
    let result = match cleanup.join_invoke() {
        Ok(output) => output,
        Err(error) => fail_with_diag(
            test_name,
            started_at,
            &started_file,
            Some(&pid_file),
            true,
            &error,
            None,
        ),
    };
    let stderr = String::from_utf8_lossy(&result.stderr);
    if result.status.code() != Some(2) || !stderr.contains("DENY") || !stderr.contains("TimeoutExpired") {
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            Some(&pid_file),
            true,
            "unexpected exit status or missing DENY/TimeoutExpired",
            Some(&result),
        );
    }
    if !stderr.contains(ADAPTER_DEADLINE_DENY_MESSAGE) {
        fail_with_diag(
            test_name,
            started_at,
            &started_file,
            Some(&pid_file),
            true,
            "denied by a different path than the adapter complete-chain deadline",
            Some(&result),
        );
    }
    drop(cleanup);
}
