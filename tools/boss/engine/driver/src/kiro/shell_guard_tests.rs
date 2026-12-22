//! Exercise the installed shell hook, including failures before authorization.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::KiroDriver;
use super::home::KiroRuntimeState;
use super::profile::{KIRO_SHELL_GUARD_DEADLINE_SECS, parse_and_validate_agent_profile_with_permission};
use super::tests::KiroTestFixture;
use crate::{AgentDriver, WorkerKind};

const TEST_GUARD_DEADLINE_SECS: f64 = 0.6;

fn deadline_command(control_dir: &Path, input: &crate::PermissionInput) -> String {
    // Load the installed, attested adapter unchanged, then shorten only the
    // parent supervisor's deadline. Its child still executes the real guard
    // chain, and the normal installed-hook test uses production timing.
    let harness = format!(
        "import runpy, sys\npath = sys.argv.pop(1)\nsys.argv[0] = path\n\
         main = runpy.run_path(path)['main']\n\
         main.__globals__['KIRO_SHELL_GUARD_DEADLINE_SECS'] = {TEST_GUARD_DEADLINE_SECS}\n\
         main()\n"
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

fn invoke(command: &str, workspace: &Path, shell: &str) -> Output {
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
    .unwrap()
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
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::write(
        &guard,
        format!(
            "import socket, time\ns = socket.socket(socket.AF_UNIX)\ns.connect({})\ns.sendall(b'started')\ntime.sleep(60)\n",
            serde_json::to_string(&socket).unwrap()
        ),
    )
    .unwrap();
    let command = deadline_command(&runtime.control_dir, &input);
    let workspace = fx.workspace.clone();
    let invoke_command = command.clone();
    let handle = std::thread::spawn(move || invoke(&invoke_command, &workspace, "pwd"));
    let start_deadline = Instant::now() + Duration::from_secs(2);
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(conn) => break conn,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < start_deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("stalled guard must have started: {error}"),
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut started = [0; 7];
    stream.read_exact(&mut started).expect("stalled guard sent started");
    assert_eq!(&started, b"started");
    stream.set_nonblocking(true).unwrap();
    let result = handle.join().expect("deadline invoke thread");
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("DENY"));
    // EOF proves the guard has exited, even before init reaps its process.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match stream.read(&mut [0]) {
            Ok(0) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => panic!("deadline left the guard running: {result:?}"),
        }
    }
}

#[tokio::test]
async fn shell_guard_deadline_denies_when_detached_descendant_retains_output_pipes() {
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
    let pid_file = fx._temp.path().join("detached.pid");
    fs::write(&guard, format!(
        "import os, time\nfrom pathlib import Path\nif os.fork() == 0:\n    os.setsid()\n    Path({}).write_text(str(os.getpid()))\n    time.sleep(60)\nelse:\n    time.sleep(60)\n",
        serde_json::to_string(&pid_file).unwrap(),
    )).unwrap();
    let command = deadline_command(&runtime.control_dir, &input);
    let workspace = fx.workspace.clone();
    let invoke_command = command.clone();
    let handle = std::thread::spawn(move || invoke(&invoke_command, &workspace, "pwd"));
    let start_deadline = Instant::now() + Duration::from_secs(2);
    let pid: i32 = loop {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse()
        {
            break pid;
        }
        assert!(Instant::now() < start_deadline, "detached guard started");
        std::thread::sleep(Duration::from_millis(10));
    };
    let result = handle.join().expect("deadline invoke thread");
    // Terminate the escaped fixture before checking the result.
    Command::new("/bin/kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stderr).contains("DENY"));
}
