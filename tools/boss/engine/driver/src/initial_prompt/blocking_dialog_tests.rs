use super::*;

#[test]
fn blocking_dialog_refuses_brief_and_submit_without_answering() {
    for after_paste in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        provision(temp.path(), temp.path(), "private sentinel", &crate::ClaudeDriver).unwrap();
        let stub = temp.path().join("driver.py");
        fs::write(
            &stub,
            format!(
                r#"
import os, select, sys, tty
from pathlib import Path
tty.setraw(0)
if {after_paste}:
    os.write(1, b'\x1b[?2004hClaude Code')
    data = b''
    while not data.endswith(b'\x1b[201~'):
        data += os.read(0, 4096)
os.write(1, b'\r\nDo you want to proceed?\r\n1. Yes\r\n2. No\r\nEsc to cancel')
while True:
    data = os.read(0, 4096)
    if data:
        Path(sys.argv[1]).write_bytes(data)
"#,
                after_paste = if after_paste { "True" } else { "False" }
            ),
        )
        .unwrap();
        let received = temp.path().join("received");
        let output = boss_command_runner::output_blocking_timeout(
            std::process::Command::new("python3")
                .arg(temp.path().join("initial-prompt.py"))
                .arg("python3")
                .arg(stub)
                .arg(&received)
                .stdin(std::process::Stdio::null()),
            Duration::from_secs(15),
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(BRIEF_NOT_DELIVERED_EXIT), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("BlockingDialogOnScreen"), "{stderr}");
        assert!(stderr.contains("Do you want to proceed?"), "{stderr}");
        assert!(!received.exists(), "dialog received input: {after_paste}");
        assert!(!delivered_marker_present(temp.path()));
        assert_eq!(
            blocking_dialog_marker(temp.path()).as_deref(),
            Some("Do you want to proceed?")
        );
    }
}

#[test]
fn every_claude_marker_is_exported_to_the_launcher() {
    use crate::AgentDriver;
    let markers = crate::ClaudeDriver.pane_monitor_spec().unwrap().blocking_dialog_markers;
    assert!(!markers.is_empty());
    let config: serde_json::Value = serde_json::from_str(&launcher_config(&crate::ClaudeDriver).unwrap()).unwrap();
    assert_eq!(config["blocking_dialog_markers"], serde_json::json!(markers));
}

#[test]
fn launcher_distinguishes_active_dialogs_from_payload_and_transcript() {
    let temp = tempfile::tempdir().unwrap();
    provision(temp.path(), temp.path(), "brief", &crate::ClaudeDriver).unwrap();
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(
            r#"
import runpy, sys
module = runpy.run_path(sys.argv[1], run_name='dialog_check')
check, error = module['check_blocking_dialog'], module['BlockingDialogOnScreen']
class View:
    def __init__(self, text): self.screen = text
    def text(self): return self.screen
import json
for case in json.loads(sys.argv[2]):
    actual = None
    try:
        check(View(case['screen'].encode()), [m.encode() for m in case['markers']], case['payload'].encode())
    except error as refusal:
        actual = refusal.marker
    assert actual == case['expected_marker'], (case['name'], actual, case['expected_marker'])
"#,
        )
        .arg(temp.path().join("initial-prompt.py"))
        .arg(include_str!("../../../../tmux/blocking_dialog_cases.json"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn launcher_refuses_an_antigravity_approval_dialog() {
    use crate::AgentDriver;
    let temp = tempfile::tempdir().unwrap();
    provision(
        temp.path(),
        temp.path(),
        "private sentinel",
        &crate::AgyDriver::default(),
    )
    .unwrap();
    // The launcher also gates on the CLI's startup log, which never appears
    // here: the dialog must be refused while the brief is still held back.
    fs::write(
        temp.path().join("settings-log-check.json"),
        serde_json::json!({"log_path": temp.path().join("agy.log"), "expected": "x"}).to_string(),
    )
    .unwrap();
    let stub = temp.path().join("driver.py");
    // The selected choice is marked `>`, and the footer shares a line with the model name.
    fs::write(
        &stub,
        r#"
import os, sys, tty
from pathlib import Path
tty.setraw(0)
os.write(1, b'\r\nRequesting permission for:\r\n   printf X > f.txt\r\nRun this command?\r\n> 1. Yes, run command\r\n  2. Yes, and always allow in this conversation\r\n  3. Yes, and always allow (Persist to settings.json)\r\n  4. No, cancel\r\nesc to cancel      Gemini 3.8 Flash \xc2\xb7 low')
while True:
    data = os.read(0, 4096)
    if data:
        Path(sys.argv[1]).write_bytes(data)
"#,
    )
    .unwrap();
    let received = temp.path().join("received");
    let output = boss_command_runner::output_blocking_timeout(
        std::process::Command::new("python3")
            .arg(temp.path().join("initial-prompt.py"))
            .arg("python3")
            .arg(stub)
            .arg(&received)
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(15),
    )
    .unwrap();
    assert_eq!(output.status.code(), Some(BRIEF_NOT_DELIVERED_EXIT), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("BlockingDialogOnScreen"),
        "{output:?}"
    );
    assert!(!received.exists(), "the dialog received input");
    assert_eq!(
        blocking_dialog_marker(temp.path()).as_deref(),
        Some("Run this command?")
    );
    assert!(
        crate::AgyDriver::default()
            .pane_monitor_spec()
            .unwrap()
            .blocking_dialog_markers
            .iter()
            .any(|marker| marker == "Run this command?")
    );
}

#[test]
fn launcher_fails_the_spawn_when_the_cli_reports_a_dropped_brief() {
    use crate::AgentDriver;
    // The vendor error discards the brief without any hook, so the launcher is
    // the only place that can see it.
    let markers = crate::AgyDriver::default().post_submit_failure_markers();
    assert_eq!(markers, ["Eligibility check failed"]);
    let temp = tempfile::tempdir().unwrap();
    provision(temp.path(), temp.path(), "private sentinel", &crate::ClaudeDriver).unwrap();
    let config_path = temp.path().join("initial-prompt.json");
    let mut config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["post_submit_failure_markers"] = serde_json::json!(markers);
    fs::write(&config_path, config.to_string()).unwrap();
    let stub = temp.path().join("driver.py");
    fs::write(
        &stub,
        r#"
import os, tty
tty.setraw(0)
os.write(1, b'\x1b[?2004hClaude Code')
data = b''
while not data.endswith(b'\x1b[201~'):
    data += os.read(0, 4096)
os.write(1, b'\r\n[Pasted text #1 +1 lines]')
while not data.endswith(b'\r'):
    data += os.read(0, 4096)
os.write(1, b'\r\nEligibility check failed: failed to fetch user info: 500 Internal Server Error\r\n')
import time
time.sleep(30)
"#,
    )
    .unwrap();
    let output = boss_command_runner::output_blocking_timeout(
        std::process::Command::new("python3")
            .arg(temp.path().join("initial-prompt.py"))
            .arg("python3")
            .arg(stub)
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(20),
    )
    .unwrap();
    // Delivered (the brief was submitted), then failed: not the undelivered code.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(delivered_marker_present(temp.path()));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("submitted brief was dropped"), "{stderr}");
    let log = fs::read_to_string(temp.path().join("initial-prompt.delivery.jsonl")).unwrap();
    assert!(log.contains("post_submit_failure"), "{log}");
}

#[test]
fn launcher_ignores_the_marker_when_it_only_appears_in_the_brief_or_mid_row() {
    use crate::AgentDriver;
    let markers = crate::AgyDriver::default().post_submit_failure_markers();
    let temp = tempfile::tempdir().unwrap();
    provision(
        temp.path(),
        temp.path(),
        "Eligibility check failed is quoted in this brief",
        &crate::ClaudeDriver,
    )
    .unwrap();
    let config_path = temp.path().join("initial-prompt.json");
    let mut config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["post_submit_failure_markers"] = serde_json::json!(markers);
    fs::write(&config_path, config.to_string()).unwrap();
    let stub = temp.path().join("driver.py");
    // The stub renders the brief literally (as agy does), repaints, then prints
    // agent output that mentions the phrase mid-row, and exits normally.
    fs::write(
        &stub,
        r#"
import os, tty, time
tty.setraw(0)
os.write(1, b'\x1b[?2004hClaude Code')
data = b''
while not data.endswith(b'\x1b[201~'):
    data += os.read(0, 4096)
os.write(1, b'\r\n> Eligibility check failed is quoted in this brief')
while not data.endswith(b'\r'):
    data += os.read(0, 4096)
time.sleep(0.5)
os.write(1, b'\r\n> Eligibility check failed is quoted in this brief')
os.write(1, b'\r\ngrep: the string Eligibility check failed appears in docs\r\n')
time.sleep(1.5)
"#,
    )
    .unwrap();
    let output = boss_command_runner::output_blocking_timeout(
        std::process::Command::new("python3")
            .arg(temp.path().join("initial-prompt.py"))
            .arg("python3")
            .arg(stub)
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(20),
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("submitted brief was dropped"), "{stderr}");
    assert!(delivered_marker_present(temp.path()));
}

/// Runs the launcher against a stub that paints `menu` (before the paste, or
/// after it when `after_paste`) and reports whether any input reached it.
fn launcher_refuses_menu(menu: &str, after_paste: bool, marker: &str, driver: &dyn crate::AgentDriver) {
    let temp = tempfile::tempdir().unwrap();
    // Claude chrome lets the paste happen; `driver`'s dialog markers are what
    // is under test, and they are what that driver exports to the launcher.
    provision(temp.path(), temp.path(), "private sentinel", &crate::ClaudeDriver).unwrap();
    let config_path = temp.path().join("initial-prompt.json");
    let mut config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["blocking_dialog_markers"] = serde_json::json!(driver.pane_monitor_spec().unwrap().blocking_dialog_markers);
    fs::write(&config_path, config.to_string()).unwrap();
    let stub = temp.path().join("driver.py");
    fs::write(
        &stub,
        format!(
            r#"
import os, sys, tty
from pathlib import Path
tty.setraw(0)
if {after_paste}:
    os.write(1, b'\x1b[?2004hClaude Code')
    data = b''
    while not data.endswith(b'\x1b[201~'):
        data += os.read(0, 4096)
os.write(1, ('\n' + {menu:?}).replace('\n', '\r\n').encode())
while True:
    data = os.read(0, 4096)
    if data:
        Path(sys.argv[1]).write_bytes(data)
"#,
            after_paste = if after_paste { "True" } else { "False" },
        ),
    )
    .unwrap();
    let received = temp.path().join("received");
    let output = boss_command_runner::output_blocking_timeout(
        std::process::Command::new("python3")
            .arg(temp.path().join("initial-prompt.py"))
            .arg("python3")
            .arg(stub)
            .arg(&received)
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(15),
    )
    .unwrap();
    // With the menu up before the paste nothing at all may arrive; with it up
    // after the paste, the Return must never arrive.
    assert_eq!(output.status.code(), Some(BRIEF_NOT_DELIVERED_EXIT), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("BlockingDialogOnScreen"),
        "{output:?}"
    );
    if after_paste {
        let data = fs::read(&received).unwrap_or_default();
        assert!(!data.contains(&b'\r'), "Return reached the menu: {data:?}");
    } else {
        assert!(!received.exists(), "the menu received input");
    }
    assert!(!delivered_marker_present(temp.path()));
    assert_eq!(blocking_dialog_marker(temp.path()).as_deref(), Some(marker));
}

#[test]
fn launcher_refuses_every_selected_startup_menu_row_before_paste_and_before_return() {
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("../../../../tmux/blocking_dialog_cases.json")).unwrap();
    let agy = crate::AgyDriver::default();
    let kiro = crate::KiroDriver::default();
    let (mut agy_checked, mut kiro_checked) = (0, 0);
    for case in cases.as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let Some(marker) = case["expected_marker"].as_str() else {
            continue;
        };
        let (driver, checked): (&dyn crate::AgentDriver, _) = if name.starts_with("agy ") {
            (&agy, &mut agy_checked)
        } else if name.starts_with("kiro V3 ") {
            (&kiro, &mut kiro_checked)
        } else {
            continue;
        };
        for after_paste in [false, true] {
            launcher_refuses_menu(case["screen"].as_str().unwrap(), after_paste, marker, driver);
        }
        *checked += 1;
    }
    assert!(agy_checked >= 4, "{agy_checked}");
    assert!(kiro_checked >= 2, "{kiro_checked}");
}

#[test]
fn launcher_ignores_rows_of_a_tall_brief_that_scrolled_off_and_reflow() {
    use crate::AgentDriver;
    let markers = crate::AgyDriver::default().post_submit_failure_markers();
    let temp = tempfile::tempdir().unwrap();
    // The marker opens an early line of a brief taller than the 50-row screen.
    let brief = format!(
        "Eligibility check failed: quoted error: 500 Internal\n{}",
        (0..80)
            .map(|n| format!("filler line {n}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    provision(temp.path(), temp.path(), &brief, &crate::ClaudeDriver).unwrap();
    let config_path = temp.path().join("initial-prompt.json");
    let mut config: serde_json::Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config["post_submit_failure_markers"] = serde_json::json!(markers);
    fs::write(&config_path, config.to_string()).unwrap();
    let stub = temp.path().join("driver.py");
    // After submit the stub re-echoes the early brief row (as the transcript
    // does), once with a prefix and once split mid-marker with the rest late.
    fs::write(
        &stub,
        r#"
import os, tty, time
tty.setraw(0)
os.write(1, b'\x1b[?2004hClaude Code')
data = b''
while not data.endswith(b'\x1b[201~'):
    data += os.read(0, 4096)
os.write(1, b'\r\n[Pasted text #1 +81 lines]')
while not data.endswith(b'\r'):
    data += os.read(0, 4096)
time.sleep(0.3)
os.write(1, b'\r\n> Eligibility check failed: quoted error: 500 Internal\r\n')
time.sleep(0.3)
os.write(1, b'\r\nEligibility check failed')
time.sleep(0.8)
os.write(1, b': discussed here\r\n')
time.sleep(1.5)
"#,
    )
    .unwrap();
    let output = boss_command_runner::output_blocking_timeout(
        std::process::Command::new("python3")
            .arg(temp.path().join("initial-prompt.py"))
            .arg("python3")
            .arg(stub)
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(20),
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("submitted brief was dropped"), "{stderr}");
    assert!(delivered_marker_present(temp.path()));
}

/// The launcher's own settings-log admission must accept the CLI 1.5.23 line
/// (`V2Migrated:false`) using the tolerated fields supplied by Rust in
/// `settings-log-check.json`, and still refuse a changed posture, an unverified
/// field, or any extra field when none are supplied.
#[test]
fn launcher_settings_log_compare_is_structural() {
    let temp = tempfile::tempdir().unwrap();
    provision(temp.path(), temp.path(), "private sentinel", &crate::ClaudeDriver).unwrap();
    let tolerated_json = serde_json::to_string(crate::agy::permissions::TOLERATED_PERMISSION_FIELDS).unwrap();
    let script = r#"
import importlib.util, json, pathlib, sys
spec = importlib.util.spec_from_file_location("launcher", sys.argv[1])
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
root = pathlib.Path(sys.argv[2])
tolerated_raw = json.loads(sys.argv[3])
tolerated = {(k, v) for k, v in tolerated_raw}
exp = "permissions=&{Allow:[read_file(/a)] Deny:[write_file(/x) write_file(/y)] Ask:[]}, toolPermission=request-review"
def line(body): return "I1 x.go:98] CLI settings initialized: " + body
ok = [exp, exp.replace("Ask:[]}", "Ask:[] V2Migrated:false}")]
bad = [
    exp.replace("Ask:[]}", "Ask:[] V2Migrated:true}"),
    exp.replace("Ask:[]}", "Ask:[] Other:false}"),
    exp.replace("Ask:[]}", "Ask:[] V2Migrated:false V2Migrated:false}"),
    exp.replace(" write_file(/y)", ""),
    exp.replace("request-review", "always-proceed"),
    exp.replace("Ask:[]", "Ask:[command(rm)]"),
    "permissions=garbled",
]
for body in ok:
    assert m.initialized_mismatch(exp, line(body), tolerated) is None, body
for body in bad:
    assert m.initialized_mismatch(exp, line(body), tolerated), body
# Without tolerated fields supplied, extra fields fail closed.
assert m.initialized_mismatch(exp, line(exp.replace("Ask:[]}", "Ask:[] V2Migrated:false}")))
# SettingsLogWatcher loads tolerated_permission_fields from settings-log-check.json.
log_path = root / "agy.log"
check_path = root / "settings-log-check.json"
check_path.write_text(json.dumps({
    "log_path": str(log_path),
    "expected": exp,
    "tolerated_permission_fields": tolerated_raw,
}))
log_path.write_text(line(exp.replace("Ask:[]}", "Ask:[] V2Migrated:false}")) + "\n")
watcher = m.SettingsLogWatcher(check_path)
assert not watcher.poll(0.0)
assert watcher.initialized
assert watcher.poll(m.SETTINGS_SETTLE + 1.0)
print("ok")
"#;
    let output = boss_command_runner::output_blocking_timeout(
        std::process::Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(script)
            .arg(temp.path().join("initial-prompt.py"))
            .arg(temp.path())
            .arg(&tolerated_json),
        Duration::from_secs(15),
    )
    .unwrap();
    assert!(output.status.success(), "{output:?}");
}
