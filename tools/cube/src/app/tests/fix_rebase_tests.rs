use super::support::{ExpectedCommand, FakeRunner};
use crate::app::fix_history::RevisionHistoryPolicy;
use std::path::Path;

#[test]
fn fix_rebase_preserves_a_clean_pr_and_flag_off_restores_the_rebase() {
    let cwd = Path::new("/ws");
    for enabled in [true, false] {
        let mut commands = vec![
            ExpectedCommand::ok(
                cwd.to_path_buf(),
                "jj",
                &["git", "remote", "list"],
                "origin git@github.com:org/repo.git\n",
            ),
            ExpectedCommand::ok(
                cwd.to_path_buf(),
                "gh",
                &["api", "repos/org/repo/pulls/77"],
                r#"{"base":{"ref":"main"},"mergeable":true}"#,
            ),
            ExpectedCommand::ok(cwd.to_path_buf(), "jj", &["git", "fetch", "--remote", "origin"], ""),
        ];
        if !enabled {
            commands.extend([
                ExpectedCommand::ok(
                    cwd.to_path_buf(),
                    "jj",
                    &["rebase", "-b", "@", "-d", "\"main\"@\"origin\"", "--ignore-immutable"],
                    "rebased",
                ),
                ExpectedCommand::ok(
                    cwd.to_path_buf(),
                    "jj",
                    &[
                        "log",
                        "-r",
                        "\"main\"@\"origin\"..@",
                        "--no-graph",
                        "-T",
                        "commit_id ++ \" conflicts=\" ++ conflict ++ \"\\n\"",
                    ],
                    "head conflicts=false\n",
                ),
            ]);
        }
        let runner = FakeRunner::new(commands);
        let policy = RevisionHistoryPolicy {
            append_only: enabled,
            ..Default::default()
        };
        let result =
            crate::app::workspace_local_rebase::rebase_with_policy(&runner, None, cwd, Some(77), None, None, &policy)
                .unwrap();
        assert_eq!(result.payload["rebased"], !enabled);
        runner.assert_exhausted();
    }
}

#[test]
fn rebase_required_rebases_clean_pr_and_reports_engine_reason() {
    let cwd = Path::new("/ws");
    let runner = FakeRunner::new(vec![
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["git", "remote", "list"],
            "origin git@github.com:org/repo.git\n",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "gh",
            &["api", "repos/org/repo/pulls/77"],
            r#"{"base":{"ref":"main"},"mergeable":true}"#,
        ),
        ExpectedCommand::ok(cwd.to_path_buf(), "jj", &["git", "fetch", "--remote", "origin"], ""),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &["rebase", "-b", "@", "-d", "\"main\"@\"origin\"", "--ignore-immutable"],
            "rebased",
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "jj",
            &[
                "log",
                "-r",
                "\"main\"@\"origin\"..@",
                "--no-graph",
                "-T",
                "commit_id ++ \" conflicts=\" ++ conflict ++ \"\\n\"",
            ],
            "head conflicts=false\n",
        ),
    ]);
    let policy = RevisionHistoryPolicy {
        append_only: true,
        rebase_required: true,
        rebase_required_reason: Some("Rebased onto current main for merge-queue CI verification".to_owned()),
    };
    let result =
        crate::app::workspace_local_rebase::rebase_with_policy(&runner, None, cwd, Some(77), None, None, &policy)
            .unwrap();
    assert_eq!(result.payload["rebased"], true);
    assert_eq!(
        result.payload["rewrite_reason"],
        "Rebased onto current main for merge-queue CI verification"
    );
    runner.assert_exhausted();
}

#[test]
fn append_only_rejects_base_flag_before_issuing_any_command() {
    let cwd = Path::new("/ws");
    let runner = FakeRunner::new(vec![]);
    let policy = RevisionHistoryPolicy {
        append_only: true,
        ..Default::default()
    };
    let err =
        crate::app::workspace_local_rebase::rebase_with_policy(&runner, None, cwd, None, Some("main"), None, &policy)
            .expect_err("--base must be rejected when append-only protection is active");
    assert!(err.to_string().contains("--pr"), "unexpected error: {err}");
    runner.assert_exhausted();
}
