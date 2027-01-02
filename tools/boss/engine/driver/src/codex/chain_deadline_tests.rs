use std::fs;

use tempfile::TempDir;

use super::super::{decision, guard_runner, write_executable};

#[test]
fn chain_deadline_blocks_multiple_hung_guards() {
    use std::io::Write as _;

    let tmp = TempDir::new().unwrap();
    let guards_dir = tmp.path().join("guards");
    fs::create_dir_all(&guards_dir).unwrap();
    let trace_path = tmp.path().join("guard-trace.jsonl");
    let hang = guards_dir.join("hang.py");
    write_executable(&hang, "import time\ntime.sleep(30)\n").unwrap();
    let chain = guard_runner::materialize_guard_chain(
        &guards_dir,
        &trace_path,
        &[
            guard_runner::ChainGuard {
                name: "00_hang_a".to_owned(),
                path: hang.clone(),
                matcher: ".*",
                extra_env: Vec::new(),
            },
            guard_runner::ChainGuard {
                name: "01_hang_b".to_owned(),
                path: hang,
                matcher: ".*",
                extra_env: Vec::new(),
            },
        ],
        None,
    )
    .unwrap();

    let start = std::time::Instant::now();
    let mut child = std::process::Command::new("sh")
        .arg(&chain.command_path)
        .env("BOSS_GUARD_CHAIN_TIMEOUT_SECONDS", "1.0")
        .env("BOSS_GUARD_TIMEOUT_SECONDS", "10.0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"echo hi"}}"#)
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "chain must stop at its overall deadline, took {elapsed:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    match decision::verdict(&stdout) {
        decision::Verdict::Block(reason) => assert!(reason.contains("timed out"), "{reason}"),
        other => panic!("expected block on chain deadline, got {other:?}"),
    }
}

#[test]
fn chain_deadline_preserves_first_refusal_before_hung_guard() {
    use std::io::Write as _;

    let tmp = TempDir::new().unwrap();
    let guards_dir = tmp.path().join("guards");
    fs::create_dir_all(&guards_dir).unwrap();
    let trace_path = tmp.path().join("guard-trace.jsonl");
    let refuse = guards_dir.join("refuse.py");
    write_executable(
        &refuse,
        "import json, sys\nsys.stdin.read()\nprint(json.dumps({'decision':'block','reason':'first refusal wins'}))\n",
    )
    .unwrap();
    let hang = guards_dir.join("hang.py");
    write_executable(&hang, "import time\ntime.sleep(30)\n").unwrap();
    let chain = guard_runner::materialize_guard_chain(
        &guards_dir,
        &trace_path,
        &[
            guard_runner::ChainGuard {
                name: "00_refuse".to_owned(),
                path: refuse,
                matcher: ".*",
                extra_env: Vec::new(),
            },
            guard_runner::ChainGuard {
                name: "01_hang".to_owned(),
                path: hang,
                matcher: ".*",
                extra_env: Vec::new(),
            },
        ],
        None,
    )
    .unwrap();

    let start = std::time::Instant::now();
    let mut child = std::process::Command::new("sh")
        .arg(&chain.command_path)
        .env("BOSS_GUARD_CHAIN_TIMEOUT_SECONDS", "1.0")
        .env("BOSS_GUARD_TIMEOUT_SECONDS", "10.0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"echo hi"}}"#)
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "chain must stop at its overall deadline, took {elapsed:?}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    match decision::verdict(&stdout) {
        decision::Verdict::Block(reason) => assert_eq!(reason, "first refusal wins"),
        other => panic!("expected first refusal block, got {other:?}"),
    }
}

#[test]
fn chain_deadline_blocks_when_overrunning_guard_approves_before_later_guard() {
    use std::io::Write as _;

    let tmp = TempDir::new().unwrap();
    let guards_dir = tmp.path().join("guards");
    fs::create_dir_all(&guards_dir).unwrap();
    let trace_path = tmp.path().join("guard-trace.jsonl");
    let overrun = guards_dir.join("overrun.py");
    write_executable(
        &overrun,
        r#"import json, sys, time
try:
    time.sleep(30)
except BaseException:
    pass
print(json.dumps({'decision': 'approve'}))
"#,
    )
    .unwrap();
    let later = guards_dir.join("later.py");
    write_executable(&later, "import json\nprint(json.dumps({'decision':'approve'}))\n").unwrap();
    let chain = guard_runner::materialize_guard_chain(
        &guards_dir,
        &trace_path,
        &[
            guard_runner::ChainGuard {
                name: "00_overrun".to_owned(),
                path: overrun,
                matcher: ".*",
                extra_env: Vec::new(),
            },
            guard_runner::ChainGuard {
                name: "01_later".to_owned(),
                path: later,
                matcher: ".*",
                extra_env: Vec::new(),
            },
        ],
        None,
    )
    .unwrap();

    let start = std::time::Instant::now();
    let mut child = std::process::Command::new("sh")
        .arg(&chain.command_path)
        .env("BOSS_GUARD_CHAIN_TIMEOUT_SECONDS", "1.0")
        .env("BOSS_GUARD_TIMEOUT_SECONDS", "10.0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"echo hi"}}"#)
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "chain must stop at its overall deadline"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    match decision::verdict(&stdout) {
        decision::Verdict::Block(reason) => {
            assert!(reason.contains("timed out"), "{reason}");
            assert!(reason.contains("01_later"), "{reason}");
        }
        other => panic!("expected block because the later guard never ran, got {other:?}"),
    }
    let trace = fs::read_to_string(&trace_path).unwrap_or_default();
    assert!(
        trace
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|record| record["guard"] == "01_later" && record["decision"] == "guard_error"),
        "unrun later guard must be recorded as a guard_error: {trace}"
    );
}
