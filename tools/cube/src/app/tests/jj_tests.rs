use std::path::PathBuf;
use std::time::Duration;

use super::support::{ExpectedCommand, FakeRunner};

use crate::command_runner::{CommandInvocation, RealCommandRunner};

use crate::app::errors::CubeError;
use crate::app::git_transport_lock::is_git_remote_transport_invocation;
use crate::app::jj::{
    is_bookkeeping_bookmark, is_retryable_backend_lock_error, is_retryable_network_error, network_cmd_timeout,
    network_cmd_total_bound, run_jj_push,
};
use crate::config::{DEFAULT_GIT_TRANSPORT_LOCK_WAIT_SECS, DEFAULT_NETWORK_RETRY_BACKOFF_MS, ScopedTestConfigEnv};

#[test]
fn is_bookkeeping_bookmark_covers_legacy_pr_aliases_and_engine_pointers() {
    assert!(is_bookkeeping_bookmark("pr/9"));
    assert!(is_bookkeeping_bookmark("boss-recovery/x"));
    assert!(is_bookkeeping_bookmark("boss-base/x"));
    assert!(is_bookkeeping_bookmark("preserved/x"));
    assert!(is_bookkeeping_bookmark("preserved-archive/x"));
    assert!(!is_bookkeeping_bookmark("boss/exec_x"));
    assert!(!is_bookkeeping_bookmark("stacked-feature"));
    assert!(!is_bookkeeping_bookmark("main"));
}

#[test]
fn is_retryable_network_error_classifies_transient_failures() {
    assert!(is_retryable_network_error(&CubeError::CommandTimedOut {
        program: "jj".to_string(),
        args: vec!["git".to_string(), "fetch".to_string()],
        timeout_secs: 120,
    }));
    assert!(is_retryable_network_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(1),
        stderr: "ssh: connect to host github.com port 22: Connection timed out".to_string(),
    }));
    // A genuine auth/logic failure must NOT be retried.
    assert!(!is_retryable_network_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(1),
        stderr: "fatal: permission denied (publickey)".to_string(),
    }));
    // Expanded signatures are on by default.
    assert!(is_retryable_network_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(1),
        stderr: "Error: failed to start SSH session: Failed getting banner; class=Ssh (23)".to_string(),
    }));
    let _legacy = ScopedTestConfigEnv::set("CUBE_EXPANDED_NETWORK_RETRY", "0");
    assert!(
        !is_retryable_network_error(&CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec![],
            status: Some(1),
            stderr: "Error: failed to start SSH session: Failed getting banner; class=Ssh (23)".to_string(),
        }),
        "off switch must restore the previous signature list"
    );
    assert!(is_retryable_network_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(1),
        stderr: "ssh: connect to host github.com port 22: Connection timed out".to_string(),
    }));
}

#[test]
fn network_cmd_total_bound_includes_lock_wait_and_backoff_when_serialized() {
    let attempts = 3_u32;
    let expected = network_cmd_timeout() * attempts
        + Duration::from_secs(DEFAULT_GIT_TRANSPORT_LOCK_WAIT_SECS) * attempts
        + Duration::from_millis(DEFAULT_NETWORK_RETRY_BACKOFF_MS)
        + Duration::from_millis(DEFAULT_NETWORK_RETRY_BACKOFF_MS) * 3;
    assert_eq!(network_cmd_total_bound(), expected);

    let _off = ScopedTestConfigEnv::set("CUBE_SERIALIZE_GIT_TRANSPORT", "0");
    let without_lock = network_cmd_timeout() * attempts
        + Duration::from_millis(DEFAULT_NETWORK_RETRY_BACKOFF_MS)
        + Duration::from_millis(DEFAULT_NETWORK_RETRY_BACKOFF_MS) * 3;
    assert_eq!(network_cmd_total_bound(), without_lock);
}

#[test]
fn git_remote_transport_invocation_recognises_push_and_fetch_shapes() {
    let cwd = PathBuf::from("/tmp/ws");
    let inv = |program: &str, args: &[&str]| CommandInvocation {
        cwd: cwd.clone(),
        program: program.to_string(),
        args: args.iter().map(|a| (*a).to_string()).collect(),
        env: Vec::new(),
    };
    assert!(is_git_remote_transport_invocation(&inv(
        "git",
        &["push", "--force-with-lease", "origin", "head"]
    )));
    assert!(is_git_remote_transport_invocation(&inv(
        "jj",
        &["git", "push", "-b", "head", "--remote", "origin"]
    )));
    assert!(is_git_remote_transport_invocation(&inv("jj", &["git", "fetch"])));
    assert!(!is_git_remote_transport_invocation(&inv(
        "jj",
        &["bookmark", "set", "head", "-r", "@"]
    )));
}

#[test]
fn is_retryable_backend_lock_error_classifies_git_lock_contention() {
    assert!(is_retryable_backend_lock_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(255),
        stderr: "Created workspace in \"/tmp/ws\"\nInternal error: Unexpected error from backend\n\
                 Caused by:\n1: Could not prepare reference edit, \"reference\"=\"refs/jj/keep/abc\"\n\
                 2: Another IO error occurred while obtaining the lock"
            .to_string(),
    }));
    assert!(is_retryable_backend_lock_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(1),
        stderr: "Unable to create '/tmp/repo/.git/refs/jj/keep/abc.lock': File exists".to_string(),
    }));
    assert!(!is_retryable_backend_lock_error(&CubeError::CommandFailed {
        program: "jj".to_string(),
        args: vec![],
        status: Some(1),
        stderr: "Error: Workspace mono-agent-001 already exists".to_string(),
    }));
    assert!(!is_retryable_backend_lock_error(&CubeError::CommandTimedOut {
        program: "jj".to_string(),
        args: vec!["workspace".to_string(), "add".to_string()],
        timeout_secs: 120,
    }));
}

#[test]
fn run_jj_push_retries_once_on_transient_failure_then_succeeds() {
    let cwd = std::env::current_dir().expect("cwd");
    let push_args = &[
        "git",
        "push",
        "-b",
        "my-feature",
        "--remote",
        "origin",
        "--allow-new",
        "--ignore-working-copy",
    ];
    let runner = FakeRunner::new(vec![
        ExpectedCommand {
            cwd: cwd.clone(),
            program: "jj".to_string(),
            args: push_args.iter().map(|a| (*a).to_string()).collect(),
            result: Err(CubeError::CommandTimedOut {
                program: "jj".to_string(),
                args: push_args.iter().map(|a| (*a).to_string()).collect(),
                timeout_secs: 300,
            }),
            creates_dir: None,
            duration: std::time::Duration::ZERO,
        },
        ExpectedCommand::ok(cwd.clone(), "jj", push_args, ""),
    ]);

    let out = run_jj_push(&runner, &RealCommandRunner::invocation(&cwd, "jj", push_args))
        .expect("should succeed after exactly one retry");
    runner.assert_exhausted();
    assert_eq!(out, "");
}

#[test]
fn run_jj_push_returns_immediately_on_non_retryable_failure() {
    let cwd = std::env::current_dir().expect("cwd");
    let push_args = &[
        "git",
        "push",
        "-b",
        "my-feature",
        "--remote",
        "origin",
        "--allow-new",
        "--ignore-working-copy",
    ];
    let runner = FakeRunner::new(vec![ExpectedCommand {
        cwd: cwd.clone(),
        program: "jj".to_string(),
        args: push_args.iter().map(|a| (*a).to_string()).collect(),
        result: Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: push_args.iter().map(|a| (*a).to_string()).collect(),
            status: Some(1),
            stderr: "fatal: permission denied (publickey)".to_string(),
        }),
        creates_dir: None,
        duration: std::time::Duration::ZERO,
    }]);

    let err = run_jj_push(&runner, &RealCommandRunner::invocation(&cwd, "jj", push_args))
        .expect_err("non-retryable failure must surface immediately");
    runner.assert_exhausted();
    assert!(matches!(err, CubeError::CommandFailed { .. }));
}

#[test]
fn run_jj_propagates_non_stale_errors_unchanged() {
    // Non-stale jj failures must not trigger recovery — only the
    // specific stale signature is treated as recoverable.
    use crate::command_runner::CommandInvocation;
    let runner = FakeRunner::new(vec![ExpectedCommand {
        cwd: PathBuf::from("/tmp/ws"),
        program: "jj".to_string(),
        args: vec!["status".to_string()],
        result: Err(CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["status".to_string()],
            status: Some(1),
            stderr: "Error: something else entirely".to_string(),
        }),
        creates_dir: None,
        duration: std::time::Duration::ZERO,
    }]);

    let invocation = CommandInvocation {
        cwd: PathBuf::from("/tmp/ws"),
        program: "jj".to_string(),
        args: vec!["status".to_string()],
        env: vec![],
    };
    let err = crate::app::jj::run_jj(&runner, None, &invocation).expect_err("non-stale failure should propagate");
    runner.assert_exhausted();
    assert!(
        matches!(err, CubeError::CommandFailed { .. }),
        "expected CommandFailed, got {err:?}"
    );
}

// ───────────────────────── workspace rebase ─────────────────────────
//
// `rebase_workspace_branch` is the testable core of `cube workspace
// rebase`: deterministic boss-branch discovery, mispositioned-`@`
// self-heal, the rebase itself, and the finish-the-job advance + push.
// These tests drive it with a scripted `FakeRunner` (strict command
// sequence) so each jj/gh invocation is pinned exactly.
