//! End-to-end tests for the `ranged_reads` Read gate: the script is run with a
//! JSON payload on stdin, and the settings wiring is checked for who gets it.

use super::super::*;
use super::helpers::*;
use crate::driver::LaunchOptions;
use boss_engine_driver::experiment_guards::{READ_RANGE_GUARD_SCRIPT, READ_RANGE_GUARD_SCRIPT_NAME};

fn run_read_guard_raw(stdin: &str) -> (String, String) {
    run_guard_script(READ_RANGE_GUARD_SCRIPT_NAME, READ_RANGE_GUARD_SCRIPT, stdin)
}

fn run_read_guard(tool_input: serde_json::Value) -> (String, String) {
    run_read_guard_raw(&serde_json::json!({"tool_name": "Read", "tool_input": tool_input}).to_string())
}

fn file_with_lines(dir: &TempDir, name: &str, lines: usize) -> String {
    let path = dir.path().join(name);
    let body: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
    std::fs::write(&path, body).unwrap();
    path.display().to_string()
}

#[test]
fn a_whole_read_of_a_file_over_the_cap_is_refused_with_a_search_hint() {
    let dir = TempDir::new().unwrap();
    let path = file_with_lines(&dir, "big.rs", 351);
    let (decision, reason) = run_read_guard(serde_json::json!({"file_path": path}));
    assert_eq!(decision, "block");
    assert!(reason.contains("351 lines"), "reason names the length: {reason}");
    assert!(
        reason.contains("rg -n"),
        "reason points at a line-numbered search: {reason}"
    );
    assert!(reason.contains("offset") && reason.contains("limit"), "{reason}");
}

#[test]
fn a_file_at_or_under_the_cap_is_read_whole() {
    let dir = TempDir::new().unwrap();
    for lines in [0, 1, 350] {
        let path = file_with_lines(&dir, &format!("f{lines}.rs"), lines);
        let (decision, _) = run_read_guard(serde_json::json!({"file_path": path}));
        assert_eq!(decision, "approve", "{lines} lines");
    }
}

#[test]
fn the_cap_counts_a_final_line_without_a_trailing_newline() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("no_newline.txt");
    let body = (1..=351).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
    std::fs::write(&path, body).unwrap();
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": path.display().to_string()}));
    assert_eq!(decision, "block");
}

#[test]
fn a_read_with_both_offset_and_limit_is_approved() {
    let dir = TempDir::new().unwrap();
    let path = file_with_lines(&dir, "big.rs", 2000);
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": path, "offset": 120, "limit": 80}));
    assert_eq!(decision, "approve");
}

#[test]
fn a_read_with_only_one_of_offset_and_limit_is_still_refused() {
    let dir = TempDir::new().unwrap();
    let path = file_with_lines(&dir, "big.rs", 2000);
    for partial in [serde_json::json!({"offset": 5}), serde_json::json!({"limit": 50})] {
        let mut input = serde_json::json!({"file_path": path});
        input
            .as_object_mut()
            .unwrap()
            .extend(partial.as_object().unwrap().clone());
        let (decision, _) = run_read_guard(input);
        assert_eq!(decision, "block", "{partial}");
    }
}

#[test]
fn a_relative_path_resolves_against_the_payload_cwd() {
    let dir = TempDir::new().unwrap();
    file_with_lines(&dir, "big.rs", 400);
    let payload = serde_json::json!({
        "tool_name": "Read",
        "cwd": dir.path().display().to_string(),
        "tool_input": {"file_path": "big.rs"},
    });
    let (decision, _) = run_read_guard_raw(&payload.to_string());
    assert_eq!(decision, "block");
}

#[test]
fn binary_missing_and_unreadable_targets_fail_open() {
    let dir = TempDir::new().unwrap();
    let binary = dir.path().join("image.png");
    let mut bytes = vec![0u8; 16];
    bytes.extend(std::iter::repeat_n(b'\n', 1000));
    std::fs::write(&binary, bytes).unwrap();
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": binary.display().to_string()}));
    assert_eq!(decision, "approve", "a binary file has no meaningful line count");

    let missing = dir.path().join("nope.rs").display().to_string();
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": missing}));
    assert_eq!(decision, "approve", "the Read tool reports its own missing-file error");

    let (decision, _) = run_read_guard(serde_json::json!({"file_path": dir.path().display().to_string()}));
    assert_eq!(decision, "approve", "a directory is not a file to count");
}

#[test]
fn an_unparseable_or_unexpected_payload_fails_open() {
    for stdin in [
        "not json at all",
        "",
        "[]",
        "null",
        r#"{"tool_name":"Read"}"#,
        r#"{"tool_name":"Read","tool_input":"x"}"#,
        r#"{"tool_name":"Read","tool_input":{"file_path":7}}"#,
        r#"{"tool_name":"Bash","tool_input":{"file_path":"/etc/hosts"}}"#,
    ] {
        let (decision, _) = run_read_guard_raw(stdin);
        assert_eq!(decision, "approve", "payload {stdin:?}");
    }
}

fn read_range_command(parsed: &serde_json::Value) -> Option<(String, String)> {
    parsed["hooks"]["PreToolUse"].as_array()?.iter().find_map(|e| {
        let command = e["hooks"][0]["command"].as_str()?;
        command
            .contains(READ_RANGE_GUARD_SCRIPT_NAME)
            .then(|| (e["matcher"].as_str().unwrap_or_default().to_owned(), command.to_owned()))
    })
}

fn treated() -> LaunchOptions {
    LaunchOptions {
        ranged_reads: true,
        ..LaunchOptions::default()
    }
}

#[test]
fn a_treated_standard_worker_gets_the_read_gate_on_the_read_tool() {
    let input = sample_input();
    let parsed: serde_json::Value =
        serde_json::from_str(&render_settings_json_with_options(&input, &ClaudeDriver, &treated())).unwrap();
    let (matcher, command) = read_range_command(&parsed).expect("treated worker carries the read gate");
    assert_eq!(matcher, "Read");
    assert!(command.contains("[ -f "), "{command}");
    assert!(command.contains("] || exit 0; python3 "), "{command}");
    assert!(
        command.contains(&shell_quote(&read_range_guard_script_path().display().to_string())),
        "{command}"
    );
    assert!(
        !parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(READ_RANGE_GUARD_SCRIPT_NAME),
        "the boss-event forwarder stays first",
    );
}

#[test]
fn control_default_reviewer_and_remote_workers_carry_no_read_gate() {
    let input = sample_input();
    let render = |input: &WorkerSetupInput, options: &LaunchOptions| -> serde_json::Value {
        serde_json::from_str(&render_settings_json_with_options(input, &ClaudeDriver, options)).unwrap()
    };
    assert!(read_range_command(&render(&input, &LaunchOptions::default())).is_none());
    assert!(
        read_range_command(&render(
            &input,
            &LaunchOptions {
                ci_watch_guard: true,
                ..LaunchOptions::default()
            }
        ))
        .is_none()
    );
    for kind in [
        WorkerKind::Reviewer,
        WorkerKind::Triage,
        WorkerKind::AnswerAgent,
        WorkerKind::ReviewGuide,
        WorkerKind::Progression,
    ] {
        let mut other = sample_input();
        other.worker_kind = kind.clone();
        assert!(
            read_range_command(&render(&other, &treated())).is_none(),
            "{kind:?} is never treated",
        );
    }
    let remote: serde_json::Value = serde_json::from_str(&render_remote_settings_json(&input, &ClaudeDriver)).unwrap();
    assert!(
        read_range_command(&remote).is_none(),
        "the script is never shipped to a remote host"
    );
}

#[test]
fn writing_the_workspace_materialises_the_read_gate_only_when_treated() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    let script = read_range_guard_script_path();
    let _ = std::fs::remove_dir_all(script.parent().unwrap());

    write_workspace_files(&input, &ClaudeDriver).unwrap();
    assert!(!script.exists(), "an untreated launch writes no read gate");

    write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
    assert_eq!(std::fs::read_to_string(&script).unwrap(), READ_RANGE_GUARD_SCRIPT);
}

#[test]
fn pages_pdf_and_notebook_reads_are_approved() {
    let dir = TempDir::new().unwrap();
    let long_text = file_with_lines(&dir, "big.rs", 400);
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": long_text, "pages": "1-5"}));
    assert_eq!(decision, "approve", "a Read that already names pages is ranged");

    let pdf = file_with_lines(&dir, "doc.pdf", 400);
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": pdf}));
    assert_eq!(decision, "approve", "PDF reads use pages, not offset/limit");

    let notebook = file_with_lines(&dir, "analysis.ipynb", 400);
    let (decision, _) = run_read_guard(serde_json::json!({"file_path": notebook}));
    assert_eq!(decision, "approve", "notebooks are not line-ranged with offset/limit");
}
