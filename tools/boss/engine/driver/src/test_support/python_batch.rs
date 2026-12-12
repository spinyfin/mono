//! Run independent hook payloads without restarting Python for each matrix row.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

// Compile once, but execute the complete script with fresh globals, stdin,
// stdout and stderr for every payload. Policy loading, integrity checks,
// forwarding and subprocess guards remain part of each invocation.
const BATCH_RUNNER: &str = r#"
import contextlib, io, json, sys
path = sys.argv[1]
script = compile(open(path).read(), path, 'exec')
payloads = json.load(sys.stdin)
results = []
sys.argv = [path]
for payload in payloads:
    stdout, stderr = io.StringIO(), io.StringIO()
    old_stdin = sys.stdin
    sys.stdin = io.StringIO(json.dumps(payload))
    status = 0
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        try:
            exec(script, {'__name__': '__main__', '__file__': path})
        except SystemExit as exit:
            status = exit.code or 0
        finally:
            sys.stdin = old_stdin
    results.append([status, stdout.getvalue(), stderr.getvalue()])
print(json.dumps(results))
"#;

pub(crate) fn run(command: &mut Command, script: &Path, payloads: &[Value]) -> Vec<(i32, String, String)> {
    let mut child = command
        .args(["-c", BATCH_RUNNER])
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn Python hook matrix");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(payloads).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "batch runner failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let results: Vec<(i32, String, String)> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(results.len(), payloads.len(), "every payload must execute");
    results
}

#[test]
fn each_payload_has_fresh_globals_and_captures_its_own_exit_and_streams() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("hook.py");
    std::fs::write(
        &script,
        "import json, sys\nassert 'previous' not in globals()\n\
         previous = json.load(sys.stdin)\nprint(previous['text'])\n\
         sys.stderr.write(previous['text'])\nsys.exit(previous['status'])\n",
    )
    .unwrap();
    let results = run(
        &mut Command::new("python3"),
        &script,
        &[
            serde_json::json!({"text": "denied", "status": 2}),
            serde_json::json!({"text": "allowed", "status": 0}),
        ],
    );
    assert_eq!(
        results,
        [
            (2, "denied\n".into(), "denied".into()),
            (0, "allowed\n".into(), "allowed".into())
        ]
    );
}
