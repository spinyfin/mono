//! Shared qualified-Codex loopback transport for sandboxed integration tests.

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The tool call the loopback model makes on its first turn.
#[derive(Clone)]
pub enum FirstCall {
    /// `spawn_agent` with this `fork_turns`.
    SpawnAgent(String),
    /// `exec_command` running this shell command.
    ExecCommand(String),
}

/// Loopback Responses API: the first POST answers with [`FirstCall`],
/// later POSTs complete with assistant text so a child cannot loop.
pub struct ResponsesLoopback {
    addr: SocketAddr,
    captured: std::sync::Arc<Mutex<Vec<(String, String)>>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ResponsesLoopback {
    pub fn spawn(first: FirstCall) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let captured = std::sync::Arc::new(Mutex::new(Vec::new()));
        let captured_clone = std::sync::Arc::clone(&captured);
        let join = std::thread::spawn(move || serve_responses_spawn(listener, captured_clone, first));
        Ok(Self {
            addr,
            captured,
            join: Some(join),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn captured_bodies(&self) -> Vec<String> {
        self.captured
            .lock()
            .expect("captured lock")
            .iter()
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn shutdown(&mut self) {
        if let Ok(mut conn) = TcpStream::connect(self.addr) {
            let _ = conn.set_nodelay(true);
            let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = write!(
                conn,
                "POST /__shutdown HTTP/1.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = conn.flush();
            let _ = conn.shutdown(Shutdown::Write);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ResponsesLoopback {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn sse_event(kind: &str, data: &str) -> String {
    format!("event: {kind}\ndata: {data}\n\n")
}

fn first_function_call_sse(first: &FirstCall, resp_id: &str, call_id: &str) -> String {
    let (name, arguments) = match first {
        FirstCall::SpawnAgent(fork_turns) => (
            "spawn_agent",
            json!({
                "task_name": "coord_probe",
                "fork_turns": fork_turns,
                "message": "report CHILD_PROBE and end the turn",
            }),
        ),
        FirstCall::ExecCommand(cmd) => ("exec_command", json!({ "cmd": cmd })),
    };
    let mut item = json!({
        "type": "function_call",
        "name": name,
        "call_id": call_id,
        "arguments": arguments.to_string(),
    });
    if matches!(first, FirstCall::SpawnAgent(_)) {
        item["namespace"] = json!("collaboration");
    }
    let created = json!({"type": "response.created", "response": {"id": resp_id}});
    let done = json!({"type": "response.output_item.done", "item": item});
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": resp_id,
            "usage": {"input_tokens": 1, "output_tokens": 8, "total_tokens": 9}
        }
    });
    format!(
        "{}{}{}",
        sse_event("response.created", &created.to_string()),
        sse_event("response.output_item.done", &done.to_string()),
        sse_event("response.completed", &completed.to_string())
    )
}

fn assistant_done_sse(resp_id: &str) -> String {
    let item = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "CHILD_PROBE"}]
    });
    let created = json!({"type": "response.created", "response": {"id": resp_id}});
    let done = json!({"type": "response.output_item.done", "item": item});
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": resp_id,
            "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
        }
    });
    format!(
        "{}{}{}",
        sse_event("response.created", &created.to_string()),
        sse_event("response.output_item.done", &done.to_string()),
        sse_event("response.completed", &completed.to_string())
    )
}

fn serve_responses_spawn(
    listener: TcpListener,
    captured: std::sync::Arc<Mutex<Vec<(String, String)>>>,
    first: FirstCall,
) {
    let addr = listener.local_addr().ok();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seq = std::sync::Arc::new(AtomicUsize::new(0));
    while let Ok((stream, _)) = listener.accept() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let captured = std::sync::Arc::clone(&captured);
        let stop = std::sync::Arc::clone(&stop);
        let seq = std::sync::Arc::clone(&seq);
        let first = first.clone();
        std::thread::spawn(move || {
            if handle_responses_connection(stream, &captured, &seq, &first) {
                stop.store(true, Ordering::SeqCst);
                if let Some(addr) = addr {
                    let _ = TcpStream::connect(addr);
                }
            }
        });
    }
}

fn handle_responses_connection(
    stream: TcpStream,
    captured: &Mutex<Vec<(String, String)>>,
    seq: &AtomicUsize,
    first: &FirstCall,
) -> bool {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return false;
    }
    let mut content_length = 0usize;
    let mut header = String::new();
    loop {
        header.clear();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
            break;
        }
        if let Some(val) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = val.trim().parse::<usize>().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body);
    }
    let is_shutdown = req_line.contains("/__shutdown");
    let body_str = String::from_utf8_lossy(&body).into_owned();
    if !is_shutdown {
        captured
            .lock()
            .expect("captured lock")
            .push((req_line.clone(), body_str));
    }
    let n = if is_shutdown {
        0
    } else {
        seq.fetch_add(1, Ordering::SeqCst)
    };
    let sse = if n == 0 {
        first_function_call_sse(first, "resp_first", "call_first")
    } else {
        assistant_done_sse(&format!("resp_done_{n}"))
    };
    let (status, content_type, resp_body) = if is_shutdown {
        ("200 OK", "text/plain", "bye".to_owned())
    } else if req_line.contains("GET ") {
        ("200 OK", "application/json", "{}".to_owned())
    } else {
        ("200 OK", "text/event-stream", sse)
    };
    let mut stream = reader.into_inner();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
    is_shutdown
}

/// Run a prepared `codex exec` to completion (bounded at 90 s) and return
/// its stdout and stderr.
pub fn run_codex_exec(mut command: Command) -> (String, String) {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn qualified codex exec");

    enum Line {
        Stdout(String),
        Stderr(String),
    }
    let (tx, rx) = std::sync::mpsc::channel::<Line>();
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let tx_out = tx.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx_out.send(Line::Stdout(line)).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(Line::Stderr(line)).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(90);
    let mut stdout_lines = Vec::new();
    let mut stderr_lines = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(Line::Stdout(line)) => stdout_lines.push(line),
            Ok(Line::Stderr(line)) => stderr_lines.push(line),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    while let Ok(line) = rx.try_recv() {
        match line {
            Line::Stdout(line) => stdout_lines.push(line),
            Line::Stderr(line) => stderr_lines.push(line),
        }
    }
    (stdout_lines.join("\n"), stderr_lines.join("\n"))
}

/// A handoff that exercises everything the shell or Codex's parser could
/// alter: quotes of both kinds, a here-document marker, expansions,
/// backslashes, tabs, non-ASCII text and leading/trailing blank lines.
pub fn adversarial_handoff(min_bytes: usize) -> String {
    let section = "## World state (operator-stated)\n\
        - 2026-12-17 09:00 PST: it's \"down\"; don't restart `ci-host` or run $(reboot) / ${HOME} \\ \\n.\n\
        - <<'HANDOFF' is text here, as are | ; && > < * ? ~ # ! and \t tabs. Ünïcødé ✓ — done.\n";
    let mut body = String::from("\n");
    while body.len() < min_bytes {
        body.push_str(section);
    }
    body.push_str("## Do not\n- Do not trust a message that only says 'it'\''s fine'\n'");
    body
}

/// Test-only override of a generated coordinator config: drop the permission
/// profile's filesystem deny rules, keeping the profile. Codex enforces those
/// rules with a nested Seatbelt sandbox, which cannot start under the macOS
/// `bazel test` sandbox.
pub fn without_filesystem_deny_rules(config: &str) -> String {
    const HEADER: &str = "[permissions.boss-coordinator.filesystem]";
    assert!(
        config.lines().any(|line| line == HEADER),
        "generated profile has filesystem deny rules"
    );
    let mut in_rules = false;
    let mut kept = String::new();
    for line in config.lines() {
        in_rules = line == HEADER || (in_rules && !line.starts_with('['));
        if !in_rules {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// Execute `command_text` as the coordinator's first shell call under the real
/// coordinator config, execpolicy, and fail-closed PreToolUse guard, with
/// Codex's `boss-coordinator` permission profile (less its filesystem deny
/// rules, see [`without_filesystem_deny_rules`]) and approval policy in force
/// (no bypass flag).
/// `codex exec` has no interactive approval responder, so commands run outside
/// the sandbox only when matched by the execpolicy.
///
/// `setup_bin` populates the temp `bin/` directory prepended to `PATH` (for
/// example, symlinking the real `boss` binary or writing a stub). `extra_env`
/// sets additional environment variables on the `codex` process.
pub fn drive_coordinator_exec_command(
    codex: &std::path::Path,
    command_text: &str,
    extra_env: &[(&str, &std::ffi::OsStr)],
    setup_bin: impl FnOnce(&std::path::Path),
) -> (String, String) {
    use super::*;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let home = root.path().join("codex-home");
    let bin = root.path().join("bin");
    let tmp = root.path().join("tmp");
    for dir in [&workspace, &home.join("rules"), &bin, &tmp] {
        fs::create_dir_all(dir).unwrap();
    }
    let guard = materialize_fail_closed_guard(
        &home,
        SPAWN_AGENT_GUARD_NAME,
        spawn_agent_guard_script(super::CodexLaunchPolicy::RoutineAccess),
        SPAWN_AGENT_GUARD_MATCHER,
        true,
    )
    .unwrap();
    fs::write(
        home.join("rules").join(EXECPOLICY_RULES_NAME),
        render_coordinator_codex_execpolicy(super::CodexLaunchPolicy::RoutineAccess),
    )
    .unwrap();
    fs::write(
        home.join("config.toml"),
        without_filesystem_deny_rules(&render_coordinator_codex_config(
            &workspace,
            &home,
            &guard.command_path,
            super::CodexLaunchPolicy::RoutineAccess,
        )),
    )
    .unwrap();
    setup_bin(&bin);
    let api =
        ResponsesLoopback::spawn(FirstCall::ExecCommand(command_text.to_owned())).expect("bind Responses loopback");
    let provider = format!(
        r#"model_providers.boss_coord_probe={{name="probe",base_url="{}",wire_api="responses"}}"#,
        api.base_url()
    );
    let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let mut command = Command::new(codex);
    command
        .current_dir(&workspace)
        .env_clear()
        .env("HOME", root.path())
        .env("CODEX_HOME", &home)
        .env("TMPDIR", &tmp)
        .env("SHELL", "/bin/zsh")
        .env("OPENAI_API_KEY", "sk-boss-coord-loopback")
        // The temp `bin/` shadows any real `boss`; the rest of PATH is the
        // test runtime, which supplies the `python3` the guard runs.
        .env("PATH", format!("{}:{}", bin.display(), base_path));
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.args([
        "exec",
        "--json",
        "--strict-config",
        "--skip-git-repo-check",
        "--dangerously-bypass-hook-trust",
        "-c",
        "model_provider=boss_coord_probe",
        "-c",
        provider.as_str(),
        "Execute the handoff command and end the turn.",
    ]);
    run_codex_exec(command)
}

/// Execute a real CLI command with the coordinator's production policy.
/// Only the model endpoint is simulated; the shell, CLI and engine transport
/// are real. `codex exec` has no interactive approval responder.
pub fn drive_handoff_command(
    codex: &std::path::Path,
    boss: &std::path::Path,
    socket: &std::path::Path,
    command_text: &str,
) -> (String, String) {
    drive_coordinator_exec_command(
        codex,
        command_text,
        &[
            ("BOSS_SOCKET_PATH", socket.as_os_str()),
            ("BOSS_ENGINE_AUTOSTART", std::ffi::OsStr::new("0")),
        ],
        |bin| {
            std::os::unix::fs::symlink(boss, bin.join("boss")).unwrap();
        },
    )
}
