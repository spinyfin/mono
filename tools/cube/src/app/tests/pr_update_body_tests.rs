//! `cube pr update` publishing in one call: body edits and push-result
//! reporting.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use tempfile::TempDir;

use super::checkleft_tests::CheckleftEnvGuard;
use super::support::{ENV_MUTEX, ExpectedCommand, FakeRunner};
use crate::app::errors::RunResult;
use crate::app::pr::{pr_update_in, pr_update_with};
use crate::app::pr_confirm::ConfirmSettings;
use crate::cli::{Cli, Command, PrCommand};

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/7";

fn update_args(extra: &[&str]) -> crate::cli::PrUpdateArgs {
    let mut argv = vec!["cube", "pr", "update", "--branch", "my-feature"];
    argv.extend_from_slice(extra);
    match Cli::parse_from(argv).command {
        Command::Pr {
            command: PrCommand::Update(args),
        } => args,
        _ => panic!("expected pr update"),
    }
}

/// Commands up to and including the PR lookup, whose JSON carries `body`.
fn lookup(cwd: &Path, body: &str) -> Vec<ExpectedCommand> {
    let list = serde_json::json!([{ "html_url": PR_URL, "body": body }]).to_string();
    vec![
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["git", "remote", "list"],
            "origin\tgit@github.com:spinyfin/mono.git\n",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["log", "-r", "my-feature", "--no-graph", "-T", "commit_id"],
            "abc123\n",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
            "abc123\n",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "gh",
            &["api", "repos/spinyfin/mono/pulls?head=spinyfin:my-feature&state=open"],
            &list,
        ),
    ]
}

/// The push and its verification against GitHub's branch head.
fn push(cwd: &Path) -> Vec<ExpectedCommand> {
    vec![
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &[
                "git",
                "push",
                "-b",
                "my-feature",
                "--remote",
                "origin",
                "--allow-new",
                "--ignore-working-copy",
            ],
            "",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["log", "-r", "my-feature", "--no-graph", "-T", "commit_id"],
            "abc123\n",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "gh",
            &["api", "repos/spinyfin/mono/branches/my-feature", "--jq", ".commit.sha"],
            "abc123\n",
        ),
    ]
}

fn patch_body(cwd: &Path, body: &str) -> ExpectedCommand {
    ExpectedCommand::ok(
        cwd.to_path_buf(),
        "gh",
        &[
            "api",
            "--method",
            "PATCH",
            "repos/spinyfin/mono/pulls/7",
            "-f",
            &format!("body={body}"),
        ],
        "{}",
    )
}

fn pr_read(cwd: &Path, json: &str) -> ExpectedCommand {
    ExpectedCommand::ok(cwd.to_path_buf(), "gh", &["api", "repos/spinyfin/mono/pulls/7"], json)
}

const SETTLED: &str = r#"{"head":{"sha":"abc123"},"mergeable":true,"mergeable_state":"clean"}"#;

fn run(runner: &FakeRunner, extra: &[&str], confirm: ConfirmSettings) -> crate::app::errors::Result<RunResult> {
    let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let _env = CheckleftEnvGuard::with_gate_disabled();
    pr_update_with(update_args(extra), runner, confirm)
}

fn quick() -> ConfirmSettings {
    ConfirmSettings::for_test(Duration::from_secs(5))
}

fn write(dir: &TempDir, name: &str, text: &str) -> String {
    let path: PathBuf = dir.path().join(name);
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

#[test]
fn update_reports_github_confirmed_head_and_mergeable_state() {
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "body");
    cmds.extend(push(&cwd));
    cmds.push(pr_read(&cwd, SETTLED));
    let runner = FakeRunner::new(cmds);

    let result = run(&runner, &[], quick()).expect("pr update");
    runner.assert_exhausted();

    assert_eq!(result.payload["action"], "updated");
    assert_eq!(result.payload["head"], "abc123");
    assert_eq!(result.payload["confirmation"], "confirmed");
    assert_eq!(result.payload["github_head"], "abc123");
    assert_eq!(result.payload["head_confirmed"], true);
    assert_eq!(result.payload["mergeable"], "mergeable");
    assert_eq!(result.payload["merge_state"], "clean");
    let mut lines = result.message.lines();
    assert_eq!(lines.next(), Some(PR_URL));
    assert_eq!(lines.next(), Some("head abc123"));
    let report = lines.next().expect("confirmation line");
    assert!(
        report.contains("head confirmed, mergeable (merge state clean)"),
        "{report}"
    );
    assert!(
        result.payload.get("body_updated").is_none(),
        "no body option, no body fields: {}",
        result.payload
    );
}

#[test]
fn update_reports_unknown_when_github_has_not_settled_by_the_bound() {
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "body");
    cmds.extend(push(&cwd));
    cmds.push(pr_read(
        &cwd,
        r#"{"head":{"sha":"abc123"},"mergeable":null,"mergeable_state":"unknown"}"#,
    ));
    let runner = FakeRunner::new(cmds);

    let result = run(&runner, &[], ConfirmSettings::for_test(Duration::ZERO)).expect("pr update");
    runner.assert_exhausted();

    assert_eq!(result.payload["confirmation"], "timed_out");
    assert_eq!(result.payload["mergeable"], "unknown");
    assert_eq!(result.payload["merge_state"], "unknown");
    assert_eq!(result.payload["head_confirmed"], true);
}

#[test]
fn update_with_the_kill_switch_off_makes_no_extra_github_read() {
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "body");
    cmds.extend(push(&cwd));
    let runner = FakeRunner::new(cmds);

    let off = ConfirmSettings {
        enabled: false,
        ..quick()
    };
    let result = run(&runner, &[], off).expect("pr update");
    runner.assert_exhausted();

    assert_eq!(result.payload["confirmation"], "disabled");
    assert_eq!(result.message, format!("{PR_URL}\nhead abc123"));
}

#[test]
fn update_with_body_file_sets_the_body_in_the_same_call() {
    let dir = TempDir::new().unwrap();
    let body = "## Summary\n\nUses `code` and $(not-run).\n";
    let file = write(&dir, "body.md", body);
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "old body");
    cmds.extend(push(&cwd));
    cmds.push(patch_body(&cwd, body));
    cmds.push(pr_read(&cwd, SETTLED));
    let runner = FakeRunner::new(cmds);

    let result = run(&runner, &["--body-file", &file], quick()).expect("pr update --body-file");
    runner.assert_exhausted();

    assert_eq!(result.payload["body_updated"], true);
    assert!(result.payload["body_section"].is_null());
}

#[test]
fn update_with_body_file_skips_the_edit_when_the_body_is_already_current() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "body.md", "same\n");
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "same\n");
    cmds.extend(push(&cwd));
    cmds.push(pr_read(&cwd, SETTLED));
    let runner = FakeRunner::new(cmds);

    let result = run(&runner, &["--body-file", &file], quick()).expect("pr update");
    runner.assert_exhausted();
    assert_eq!(result.payload["body_updated"], false);
}

#[test]
fn update_with_body_section_replaces_only_that_section() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "evidence.md", "ran the tests: 12 passed\n");
    let current = "## Summary\n\nDoes a thing.\n\n## Evidence\n\nnothing yet\n\n## Notes\n\nn\n";
    let expected = "## Summary\n\nDoes a thing.\n\n## Evidence\n\nran the tests: 12 passed\n\n## Notes\n\nn\n";
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, current);
    cmds.extend(push(&cwd));
    cmds.push(pr_read(&cwd, &serde_json::json!({"body": current}).to_string()));
    cmds.push(patch_body(&cwd, expected));
    cmds.push(pr_read(&cwd, SETTLED));
    let runner = FakeRunner::new(cmds);

    let result = run(
        &runner,
        &["--body-section", "Evidence", "--section-file", &file],
        quick(),
    )
    .expect("pr update --body-section");
    runner.assert_exhausted();

    assert_eq!(result.payload["body_updated"], true);
    assert_eq!(result.payload["body_section"], "Evidence");
    assert_eq!(result.payload["body_section_action"], "replaced");
}

#[test]
fn update_with_body_section_inserts_when_the_pr_body_is_empty() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "evidence.md", "ran it\n");
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "");
    cmds.extend(push(&cwd));
    cmds.push(pr_read(&cwd, r#"{"body":null}"#));
    cmds.push(patch_body(&cwd, "## Evidence\n\nran it\n"));
    cmds.push(pr_read(&cwd, SETTLED));
    let runner = FakeRunner::new(cmds);

    let result = run(
        &runner,
        &["--body-section", "Evidence", "--section-file", &file],
        quick(),
    )
    .expect("pr update --body-section");
    runner.assert_exhausted();

    assert_eq!(result.payload["body_section_action"], "inserted");
}

#[test]
fn update_with_a_duplicate_heading_refuses_before_pushing() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "evidence.md", "ran it\n");
    let cwd = std::env::current_dir().unwrap();
    // Only the lookup runs: the duplicate heading stops the call before the push.
    let runner = FakeRunner::new(lookup(&cwd, "## Evidence\n\na\n\n## Evidence\n\nb\n"));

    let err = run(
        &runner,
        &["--body-section", "Evidence", "--section-file", &file],
        quick(),
    )
    .expect_err("duplicate heading must refuse");
    runner.assert_exhausted();
    assert!(err.to_string().contains("2 `## Evidence` sections"), "{err}");
}

#[test]
fn update_reports_a_landed_push_when_the_body_edit_fails() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "body.md", "new\n");
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "old");
    cmds.extend(push(&cwd));
    cmds.push(ExpectedCommand::failing(
        cwd.clone(),
        "gh",
        &[
            "api",
            "--method",
            "PATCH",
            "repos/spinyfin/mono/pulls/7",
            "-f",
            "body=new\n",
        ],
        "HTTP 422",
    ));
    let runner = FakeRunner::new(cmds);

    let err = run(&runner, &["--body-file", &file], quick()).expect_err("body edit failed");
    runner.assert_exhausted();
    let msg = err.to_string();
    assert!(msg.contains("push of `my-feature` landed at abc123"), "{msg}");
    assert!(msg.contains("HTTP 422"), "{msg}");
}

#[test]
fn update_body_flags_conflict_and_section_flags_come_together() {
    let parse = |argv: &[&str]| {
        let mut full = vec!["cube", "pr", "update"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full)
    };
    assert!(parse(&["--body-file", "b.md"]).is_ok());
    assert!(parse(&["--body-section", "Evidence", "--section-file", "e.md"]).is_ok());
    assert!(parse(&["--body-section", "Evidence"]).is_err());
    assert!(parse(&["--section-file", "e.md"]).is_err());
    assert!(parse(&["--body-file", "b.md", "--body-section", "E", "--section-file", "e.md"]).is_err());
}

#[test]
fn section_edit_refuses_concurrent_changes_after_the_push_even_without_confirmation() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "evidence.md", "new evidence");
    let current = "## Summary\n\nold summary\n\n## Evidence\n\nold evidence\n";
    let concurrent = current.replace("old summary", "concurrent summary");
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, current);
    cmds.extend(push(&cwd));
    cmds.push(pr_read(&cwd, &serde_json::json!({"body": concurrent}).to_string()));
    // No PATCH is permitted after the read detects the unrelated edit.
    let runner = FakeRunner::new(cmds);
    let err = run(
        &runner,
        &["--body-section", "Evidence", "--section-file", &file],
        ConfirmSettings {
            enabled: false,
            ..quick()
        },
    )
    .expect_err("must preserve the concurrent summary");
    runner.assert_exhausted();
    let message = err.to_string();
    assert!(message.contains("push of `my-feature` landed at abc123"), "{message}");
    assert!(message.contains("body changed during publication"), "{message}");
    assert!(message.contains("Re-run the same"), "{message}");
}

#[test]
fn section_edit_refuses_an_unreadable_post_push_body() {
    let dir = TempDir::new().unwrap();
    let file = write(&dir, "evidence.md", "new evidence");
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, "## Evidence\n\nold\n");
    cmds.extend(push(&cwd));
    cmds.push(pr_read(&cwd, "{}"));
    let runner = FakeRunner::new(cmds);
    let err = run(
        &runner,
        &["--body-section", "Evidence", "--section-file", &file],
        quick(),
    )
    .expect_err("missing body must refuse");
    runner.assert_exhausted();
    assert!(
        err.to_string().contains("latest PR response has no body field"),
        "{err}"
    );
}

fn run_protected(
    runner: &FakeRunner,
    extra: &[&str],
    confirm: ConfirmSettings,
) -> crate::app::errors::Result<RunResult> {
    let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let _checkleft = CheckleftEnvGuard::with_gate_disabled();
    pr_update_with(update_args(extra), runner, confirm)
}

fn rewrite_probe(cwd: &Path) -> Vec<ExpectedCommand> {
    let old_sha = "0000000000000000000000000000000000000001";
    vec![
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "/boss",
            &["pr", "status", "--json"],
            r#"{"append_only":true}"#,
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "gh",
            &["api", "repos/spinyfin/mono/branches/my-feature", "--jq", ".commit.sha"],
            &format!("{old_sha}\n"),
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["log", "-r", "my-feature", "--no-graph", "-T", "commit_id"],
            "abc123\n",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &[
                "log",
                "-r",
                &format!("present({old_sha}) & ancestors(abc123)"),
                "--no-graph",
                "-T",
                "commit_id",
            ],
            "",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &[
                "log",
                "-r",
                "remote_bookmarks(exact:\"my-feature\", exact:\"origin\")",
                "--no-graph",
                "-T",
                "commit_id",
            ],
            &format!("{old_sha}\n"),
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &[
                "log",
                "-r",
                &format!("({old_sha}..abc123) & (conflicts() | description(exact:\"\"))"),
                "--no-graph",
                "-T",
                r#"commit_id.short() ++ "\t" ++ change_id.short() ++ "\t" ++ if(conflict, "conflict", "") ++ "\t" ++ if(description, "", "empty-description") ++ "\n""#,
            ],
            "",
        ),
    ]
}

/// The lease-protected push of an authorised rewrite, issued from a directory
/// holding just enough of a jj workspace to name its Git store.
fn rewrite_push(workspace: &Path) -> Vec<ExpectedCommand> {
    let store = workspace.join(".jj/repo/store");
    std::fs::create_dir_all(store.join("git")).unwrap();
    std::fs::write(store.join("git_target"), "git").unwrap();
    let git_dir = std::fs::canonicalize(store.join("git")).unwrap().display().to_string();
    let mut commands = vec![
        ExpectedCommand::ok(
            workspace.to_path_buf(),
            "git",
            &[
                "--git-dir",
                &git_dir,
                "push",
                "--porcelain",
                "--force-with-lease=refs/heads/my-feature:0000000000000000000000000000000000000001",
                "origin",
                "abc123:refs/heads/my-feature",
            ],
            "",
        ),
        ExpectedCommand::ok(
            workspace.to_path_buf(),
            "jj",
            &["git", "import", "--ignore-working-copy"],
            "",
        ),
    ];
    // The verification that follows is the same as after an ordinary push.
    commands.extend(push(workspace).into_iter().skip(1));
    commands
}

#[test]
fn protected_rewrite_with_body_file_introducing_reason_patches_before_push() {
    let dir = TempDir::new().unwrap();
    let reason = "Rebased onto main to resolve merge conflicts";
    let new_body = format!("## Summary\n\nFix.\n\n## Rewrite\n\n{reason}\n");
    let file = write(&dir, "body.md", &new_body);
    let workspace = TempDir::new().unwrap();
    let cwd = workspace.path().to_path_buf();
    let mut cmds = lookup(&cwd, "## Summary\n\nFix.\n");
    cmds.extend(rewrite_probe(&cwd));
    // Authorizing body edit must be published BEFORE the non-fast-forward push,
    // and must not be PATCHed a second time afterward.
    cmds.push(patch_body(&cwd, &new_body));
    cmds.extend(rewrite_push(&cwd));
    cmds.push(pr_read(&cwd, SETTLED));
    let runner = FakeRunner::new(cmds).in_worker_session();

    let args = update_args(&["--body-file", &file, "--rewrite-reason", reason]);
    let result = {
        let _lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _checkleft = CheckleftEnvGuard::with_gate_disabled();
        pr_update_in(cwd.clone(), args, &runner, quick())
    }
    .expect("body edit introducing rewrite reason should authorize and publish");
    runner.assert_exhausted();
    assert_eq!(result.payload["body_updated"], true);
}

#[test]
fn protected_rewrite_with_body_section_aborts_before_push_on_concurrent_edit() {
    let dir = TempDir::new().unwrap();
    let reason = "Rebased onto main to resolve merge conflicts";
    let file = write(&dir, "rewrite.md", reason);
    let current = "## Summary\n\nold summary\n";
    let concurrent = "## Summary\n\nconcurrent summary\n";
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, current);
    cmds.extend(rewrite_probe(&cwd));
    // Concurrent-section-edit check runs before any PATCH or push.
    cmds.push(pr_read(&cwd, &serde_json::json!({"body": concurrent}).to_string()));
    let runner = FakeRunner::new(cmds).in_worker_session();

    let err = run_protected(
        &runner,
        &[
            "--body-section",
            "Rewrite",
            "--section-file",
            &file,
            "--rewrite-reason",
            reason,
        ],
        quick(),
    )
    .expect_err("concurrent body edit must abort before pushing rewrite");
    runner.assert_exhausted();
    assert!(
        err.to_string().contains("refusing to push rewrite"),
        "unexpected error: {err}"
    );
    assert!(
        err.to_string().contains("body changed during publication"),
        "unexpected error: {err}"
    );
}

#[test]
fn protected_rewrite_rejects_body_edit_that_removes_existing_reason() {
    let dir = TempDir::new().unwrap();
    let reason = "Rebased onto main to resolve merge conflicts";
    let old_body = format!("## Summary\n\nFix.\n\n## Rewrite\n\n{reason}\n");
    let stripped_body = "## Summary\n\nFix.\n";
    let file = write(&dir, "body.md", stripped_body);
    let cwd = std::env::current_dir().unwrap();
    let mut cmds = lookup(&cwd, &old_body);
    // The missing reason stops the probe before the rewrite-only checks.
    cmds.extend(rewrite_probe(&cwd).into_iter().take(4));
    // Neither PATCH nor push should be attempted when the resulting body omits the reason.
    let runner = FakeRunner::new(cmds).in_worker_session();

    let err = run_protected(&runner, &["--body-file", &file, "--rewrite-reason", reason], quick())
        .expect_err("removing rewrite reason in the same call must be rejected");
    runner.assert_exhausted();
    assert!(err.to_string().contains("--rewrite-reason"), "unexpected error: {err}");
}
