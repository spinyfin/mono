use std::cell::RefCell;
use std::time::Duration;

use super::*;
use crate::app::errors::CubeError;
use crate::app::fix_history::{RevisionHistoryPolicy, push_append, read_policy, validate_rewrite_reason};
use crate::app::tests::support::{ExpectedCommand, FakeRunner};
use crate::command_runner::{CommandInvocation, CommandRunner};

#[test]
fn append_push_preserves_prior_commits_and_refuses_rewrites_and_concurrent_updates() {
    let f = Fixture::new();
    let remote = f._dir.path().join("remote.git");
    RealCommandRunner
        .run(&RealCommandRunner::invocation(
            f._dir.path(),
            "git",
            &["init", "--bare", remote.to_str().unwrap()],
        ))
        .unwrap();
    let original = f.jj(&f.ws, &["log", "-r", "feat", "--no-graph", "-T", "commit_id"]);
    let publish = |head: &str| push_append(&f.runner, &f.ws, remote.to_str().unwrap(), "fix", head.trim());
    publish(&original).unwrap();
    f.jj(&f.ws, &["new", original.trim(), "-m", "Fix CI"]);
    std::fs::write(f.ws.join("fix.txt"), "CI fix\n").unwrap();
    let first = f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    publish(&first).unwrap();
    f.jj(&f.ws, &["new", "-m", "Fix review finding"]);
    std::fs::write(f.ws.join("review.txt"), "review fix\n").unwrap();
    let second = f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    publish(&second).unwrap();
    let ancestors = f.jj(
        &f.ws,
        &["log", "-r", "ancestors(@)", "--no-graph", "-T", "commit_id ++ \"\\n\""],
    );
    assert!(ancestors.contains(original.trim()));
    assert!(ancestors.contains(first.trim()));

    f.jj(&f.ws, &["describe", "-m", "Reword published review fix"]);
    let rewritten = f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert!(
        publish(&rewritten).is_err(),
        "rewrites must not become implicit force pushes"
    );
    f.jj(&f.ws, &["new", first.trim(), "-m", "Concurrent fix"]);
    std::fs::write(f.ws.join("concurrent.txt"), "concurrent\n").unwrap();
    let concurrent = f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert!(
        publish(&concurrent).is_err(),
        "server rejects a head advanced since the ancestry check"
    );
    let remote_head = RealCommandRunner
        .run(&RealCommandRunner::invocation(
            &f.ws,
            "git",
            &["ls-remote", remote.to_str().unwrap(), "refs/heads/fix"],
        ))
        .unwrap();
    assert!(remote_head.starts_with(second.trim()));
}

#[test]
fn policy_is_read_live_and_rewrite_exceptions_require_a_published_explanation() {
    let cwd = Path::new("/workspace");
    let runner = FakeRunner::new(vec![
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "/boss",
            &["pr", "status", "--json"],
            r#"{"append_only":true,"rebase_required":true,"rebase_required_reason":"Rebased onto current main for merge-queue CI verification"}"#,
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "/boss",
            &["pr", "status", "--json"],
            r#"{"append_only":false}"#,
        ),
    ]);
    assert_eq!(
        read_policy(&runner, cwd, "/boss").unwrap(),
        RevisionHistoryPolicy {
            append_only: true,
            rebase_required: true,
            rebase_required_reason: Some("Rebased onto current main for merge-queue CI verification".to_owned()),
        }
    );
    assert_eq!(
        read_policy(&runner, cwd, "/boss").unwrap(),
        RevisionHistoryPolicy {
            append_only: false,
            rebase_required: false,
            rebase_required_reason: None,
        }
    );
    runner.assert_exhausted();
    assert!(validate_rewrite_reason(None, "").is_err());
    assert!(validate_rewrite_reason(Some(" "), " ").is_err());
    assert!(validate_rewrite_reason(Some("Resolve merge conflicts"), "Ordinary fix").is_err());
    validate_rewrite_reason(Some("Resolve merge conflicts"), "History: Resolve merge conflicts").unwrap();
}

/// Runner that enforces `push_append` uses `run_with_timeout` (never unbounded
/// `run`) and records every bounded push attempt.
struct BoundedPushRunner {
    inner: FakeRunner,
    timeouts: RefCell<Vec<Duration>>,
}

impl CommandRunner for BoundedPushRunner {
    fn run(&self, invocation: &CommandInvocation) -> crate::app::errors::Result<String> {
        panic!(
            "push_append must use run_with_timeout, not unbounded run: {} {:?}",
            invocation.program, invocation.args
        );
    }

    fn run_with_timeout(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
    ) -> crate::app::errors::Result<String> {
        self.timeouts.borrow_mut().push(timeout);
        self.inner.run_with_timeout(invocation, timeout)
    }
}

#[test]
fn push_append_uses_bounded_timeout_and_retries_transient_transport_error() {
    let f = Fixture::new();
    let git_dir = crate::app::pr_head::store_git_dir(&f.ws).unwrap();
    let git_dir_str = git_dir.display().to_string();
    let args = &[
        "--git-dir",
        git_dir_str.as_str(),
        "push",
        "--no-force",
        "origin",
        "deadbeef:refs/heads/fix",
    ];
    let runner = BoundedPushRunner {
        inner: FakeRunner::new(vec![
            ExpectedCommand {
                cwd: f.ws.clone(),
                program: "git".to_string(),
                args: args.iter().map(|a| (*a).to_string()).collect(),
                result: Err(CubeError::CommandTimedOut {
                    program: "git".to_string(),
                    args: args.iter().map(|a| (*a).to_string()).collect(),
                    timeout_secs: 300,
                }),
                creates_dir: None,
                duration: Duration::ZERO,
            },
            ExpectedCommand::ok(f.ws.clone(), "git", args, ""),
        ]),
        timeouts: RefCell::new(Vec::new()),
    };

    push_append(&runner, &f.ws, "origin", "fix", "deadbeef")
        .expect("transient push timeout should retry once and succeed");
    runner.inner.assert_exhausted();
    let timeouts = runner.timeouts.borrow();
    assert_eq!(timeouts.len(), 2, "expected initial attempt + 1 retry");
    assert!(timeouts.iter().all(|t| *t >= Duration::from_secs(5)));
}

#[test]
fn push_append_does_not_retry_non_fast_forward_rejection() {
    let f = Fixture::new();
    let git_dir = crate::app::pr_head::store_git_dir(&f.ws).unwrap();
    let git_dir_str = git_dir.display().to_string();
    let args = &[
        "--git-dir",
        git_dir_str.as_str(),
        "push",
        "--no-force",
        "origin",
        "deadbeef:refs/heads/fix",
    ];
    let runner = BoundedPushRunner {
        inner: FakeRunner::new(vec![ExpectedCommand {
            cwd: f.ws.clone(),
            program: "git".to_string(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            result: Err(CubeError::CommandFailed {
                program: "git".to_string(),
                args: args.iter().map(|a| (*a).to_string()).collect(),
                status: Some(1),
                stderr: "! [rejected] deadbeef -> fix (non-fast-forward)".to_string(),
            }),
            creates_dir: None,
            duration: Duration::ZERO,
        }]),
        timeouts: RefCell::new(Vec::new()),
    };

    let err = push_append(&runner, &f.ws, "origin", "fix", "deadbeef")
        .expect_err("non-fast-forward rejection must fail immediately");
    assert!(err.to_string().contains("non-fast-forward"), "{err}");
    runner.inner.assert_exhausted();
    assert_eq!(runner.timeouts.borrow().len(), 1, "must not retry non-fast-forward");
}
