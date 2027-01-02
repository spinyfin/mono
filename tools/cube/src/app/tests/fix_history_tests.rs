use std::cell::RefCell;
use std::time::Duration;

use super::*;
use crate::app::errors::CubeError;
use crate::app::fix_history::{
    ProtectedPublish, RevisionHistoryPolicy, publish_protected, push_append, push_rewrite, read_create_draft,
    read_policy, validate_rewrite_reason,
};
use crate::app::pr::PrContext;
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
    let output = publish(&first).unwrap();
    assert!(
        crate::app::fix_history::transport_updated_ref(&output, "fix", original.trim(), first.trim()),
        "{output}"
    );
    let noop = publish(&first).unwrap();
    assert!(
        !crate::app::fix_history::transport_updated_ref(&noop, "fix", original.trim(), first.trim()),
        "{noop}"
    );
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

#[test]
fn an_unreadable_draft_policy_is_refused_rather_than_guessed() {
    let cwd = Path::new("/workspace");
    let runner = FakeRunner::new(vec![ExpectedCommand::ok(
        cwd.to_path_buf(),
        "/boss",
        &["pr", "status", "--json"],
        r#"{"create_draft":"yes"}"#,
    )]);
    let error = read_create_draft(&runner, cwd, "/boss").unwrap_err().to_string();
    runner.assert_exhausted();
    assert!(error.contains("create_draft"), "{error}");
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
        if invocation.program == "git" {
            self.timeouts.borrow_mut().push(timeout);
        }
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
        "--porcelain",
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
            ExpectedCommand::ok(f.ws.clone(), "jj", &["git", "import", "--ignore-working-copy"], ""),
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
        "--porcelain",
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

/// Test runner for `publish_protected`: mocks `gh api` to return the remote
/// head SHA, delegates `jj` and `git` commands to the fixture's hermetic
/// runner, and records every `git` invocation so tests can assert no push was
/// issued.
struct ProtectedPublishRunner<'a> {
    inner: &'a dyn CommandRunner,
    remote_sha: String,
    git_calls: RefCell<Vec<Vec<String>>>,
}

impl<'a> ProtectedPublishRunner<'a> {
    fn new(inner: &'a dyn CommandRunner, remote_sha: impl Into<String>) -> Self {
        Self {
            inner,
            remote_sha: remote_sha.into(),
            git_calls: RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for ProtectedPublishRunner<'_> {
    fn run(&self, invocation: &CommandInvocation) -> crate::app::errors::Result<String> {
        if invocation.program == "gh" {
            return Ok(format!("{}\n", self.remote_sha));
        }
        if invocation.program == "git" {
            self.git_calls.borrow_mut().push(invocation.args.clone());
        }
        self.inner.run(invocation)
    }

    fn run_with_timeout(
        &self,
        invocation: &CommandInvocation,
        timeout: Duration,
    ) -> crate::app::errors::Result<String> {
        if invocation.program == "git" {
            self.git_calls.borrow_mut().push(invocation.args.clone());
        }
        self.inner.run_with_timeout(invocation, timeout)
    }
}

fn init_bare_remote_with_feat(f: &Fixture) -> (std::path::PathBuf, String, PrContext) {
    let remote = f._dir.path().join("remote.git");
    RealCommandRunner
        .run(&RealCommandRunner::invocation(
            f._dir.path(),
            "git",
            &["init", "--bare", remote.to_str().unwrap()],
        ))
        .unwrap();
    let original = f
        .jj(&f.ws, &["log", "-r", "feat", "--no-graph", "-T", "commit_id"])
        .trim()
        .to_string();
    push_append(&f.runner, &f.ws, remote.to_str().unwrap(), "feat", &original).unwrap();
    let ctx = PrContext {
        cwd: f.ws.clone(),
        github_remote: remote.to_str().unwrap().to_string(),
        owner_repo: "spinyfin/mono".to_string(),
        branch: "feat".to_string(),
    };
    (remote, original, ctx)
}

#[test]
fn publish_protected_refuses_undescribed_commit_at_tip_and_below_tip_without_pushing() {
    let f = Fixture::new();
    let (_remote, original, ctx) = init_bare_remote_with_feat(&f);

    // Case 1: undescribed commit at the branch tip.
    f.jj(&f.ws, &["new", &original]);
    std::fs::write(f.ws.join("undescribed.txt"), "work\n").unwrap();
    f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@"]);
    let undescribed_short = f
        .jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id.short()"])
        .trim()
        .to_string();

    let runner = ProtectedPublishRunner::new(&f.runner, &original);
    let err = publish_protected(&runner, &ctx, None, None)
        .expect_err("undescribed tip commit must be refused before git push");
    let msg = err.to_string();
    assert!(msg.contains(&undescribed_short), "error should name commit: {msg}");
    assert!(msg.contains("has no description"), "error should explain reason: {msg}");
    assert!(
        runner.git_calls.borrow().is_empty(),
        "no git push may be issued for undescribed tip: {:?}",
        runner.git_calls.borrow()
    );

    // Case 2: undescribed commit below a described tip commit.
    f.jj(&f.ws, &["new", "-m", "Described tip commit"]);
    std::fs::write(f.ws.join("described.txt"), "tip\n").unwrap();
    f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@"]);

    let runner = ProtectedPublishRunner::new(&f.runner, &original);
    let err = publish_protected(&runner, &ctx, None, None)
        .expect_err("undescribed ancestor commit must be refused before git push");
    let msg = err.to_string();
    assert!(
        msg.contains(&undescribed_short),
        "error should name undescribed ancestor commit: {msg}"
    );
    assert!(msg.contains("has no description"), "error should explain reason: {msg}");
    assert!(
        runner.git_calls.borrow().is_empty(),
        "no git push may be issued when an ancestor is undescribed: {:?}",
        runner.git_calls.borrow()
    );

    // Once the ancestor is described, publish_protected appends cleanly.
    f.jj(&f.ws, &["describe", "@-", "-m", "Describe the earlier commit"]);
    let runner = ProtectedPublishRunner::new(&f.runner, &original);
    let outcome =
        publish_protected(&runner, &ctx, None, None).expect("fully described non-conflicted commits should append");
    assert_eq!(outcome, ProtectedPublish::Appended);
    assert_eq!(runner.git_calls.borrow().len(), 1, "expected exactly one git push");
}

#[test]
fn publish_protected_refuses_conflicted_commit_at_tip_and_below_tip_without_pushing() {
    let f = Fixture::new();
    let (_remote, original, ctx) = init_bare_remote_with_feat(&f);

    // Create a sibling branch from main that edits the same file differently so
    // merging it into `feat` produces a real jj conflict.
    f.jj(&f.ws, &["new", "main", "-m", "Side change"]);
    std::fs::write(f.ws.join("shared.txt"), "from side\n").unwrap();
    let side = f
        .jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"])
        .trim()
        .to_string();

    f.jj(&f.ws, &["new", &original, "-m", "Base edit on feat"]);
    std::fs::write(f.ws.join("shared.txt"), "from feat\n").unwrap();
    let feat_edit = f
        .jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id"])
        .trim()
        .to_string();

    // Case 1: conflicted merge commit at the tip.
    f.jj(&f.ws, &["new", &feat_edit, &side, "-m", "Merge side with conflict"]);
    f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@"]);
    let conflicted_short = f
        .jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "commit_id.short()"])
        .trim()
        .to_string();
    assert_eq!(
        f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "conflict"]).trim(),
        "true",
        "fixture setup must produce a real jj conflict"
    );

    let runner = ProtectedPublishRunner::new(&f.runner, &original);
    let err = publish_protected(&runner, &ctx, None, None)
        .expect_err("conflicted tip commit must be refused before git push");
    let msg = err.to_string();
    assert!(msg.contains(&conflicted_short), "error should name commit: {msg}");
    assert!(msg.contains("has conflict"), "error should explain reason: {msg}");
    assert!(
        runner.git_calls.borrow().is_empty(),
        "no git push may be issued for conflicted tip: {:?}",
        runner.git_calls.borrow()
    );

    // Case 2: conflict resolved in a child commit, leaving the conflicted commit below the tip.
    f.jj(&f.ws, &["new", "-m", "Resolve conflict in child"]);
    std::fs::write(f.ws.join("shared.txt"), "resolved\n").unwrap();
    f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@"]);
    assert_eq!(
        f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "conflict"]).trim(),
        "false",
        "tip commit should be conflict-free while ancestor remains conflicted"
    );

    let runner = ProtectedPublishRunner::new(&f.runner, &original);
    let err = publish_protected(&runner, &ctx, None, None)
        .expect_err("conflicted ancestor commit must be refused before git push");
    let msg = err.to_string();
    assert!(
        msg.contains(&conflicted_short),
        "error should name conflicted ancestor commit: {msg}"
    );
    assert!(msg.contains("has conflict"), "error should explain reason: {msg}");
    assert!(
        runner.git_calls.borrow().is_empty(),
        "no git push may be issued when an ancestor is conflicted: {:?}",
        runner.git_calls.borrow()
    );
}

#[test]
fn transport_receipt_requires_an_actual_update_of_the_expected_ref() {
    use crate::app::fix_history::transport_updated_ref;
    let before = "1111111111111111111111111111111111111111";
    let after = "2222222222222222222222222222222222222222";
    assert!(transport_updated_ref(
        " \tlocal:refs/heads/fix\t1111111..2222222\n",
        "fix",
        before,
        after
    ));
    assert!(transport_updated_ref(
        "+\tlocal:refs/heads/fix\t1111111...2222222 (forced update)\n",
        "fix",
        before,
        after
    ));
    for output in [
        "+\tlocal:refs/heads/fix\t3333333...2222222 (forced update)",
        "=\tlocal:refs/heads/fix\t[up to date]",
        "!\tlocal:refs/heads/fix\t[rejected]",
        " \tlocal:refs/heads/fix\t3333333..2222222",
        " \tlocal:refs/heads/other\t1111111..2222222",
        "Nothing changed.",
    ] {
        assert!(!transport_updated_ref(output, "fix", before, after), "{output}");
    }
}

#[test]
fn an_authorised_rewrite_push_reports_the_head_it_replaced_and_a_rejected_one_does_not() {
    let f = Fixture::new();
    let remote = f._dir.path().join("remote.git");
    let remote = remote.to_str().unwrap();
    let git = |args: &[&str]| {
        RealCommandRunner
            .run(&RealCommandRunner::invocation(f._dir.path(), "git", args))
            .unwrap()
    };
    git(&["init", "--bare", remote]);
    let commit_id = |revision: &str| {
        f.jj(&f.ws, &["log", "-r", revision, "--no-graph", "-T", "commit_id"])
            .trim()
            .to_string()
    };
    f.jj(&f.ws, &["git", "remote", "add", "hub", remote]);
    let original = commit_id("feat");
    push_append(&f.runner, &f.ws, "hub", "feat", &original).unwrap();
    let ctx = PrContext {
        cwd: f.ws.clone(),
        github_remote: "hub".to_string(),
        owner_repo: "spinyfin/mono".to_string(),
        branch: "feat".to_string(),
    };
    let reason = "Rebased to resolve merge conflicts";
    let rewrite = |message: &str| {
        f.jj(&f.ws, &["new", "main", "-m", message]);
        std::fs::write(f.ws.join("rebased.txt"), message).unwrap();
        f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@", "--allow-backwards"]);
        commit_id("@")
    };
    let remote_head = || {
        git(&["--git-dir", remote, "rev-parse", "refs/heads/feat"])
            .trim()
            .to_string()
    };

    let rebased = rewrite("Rebased work");
    let runner = ProtectedPublishRunner::new(&f.runner, &original);
    let outcome = publish_protected(&runner, &ctx, Some(reason), Some(reason)).unwrap();
    assert_eq!(
        outcome,
        ProtectedPublish::RewriteAuthorized {
            before: original.clone(),
            head: rebased.clone(),
        }
    );
    let receipt = push_rewrite(&f.runner, &f.ws, "hub", "feat", &original, &rebased).unwrap();
    assert_eq!(receipt, Some(format!("cube ref-update {original} {rebased}")));
    assert_eq!(remote_head(), rebased);

    // Someone else moves the branch after the head it should replace was read.
    git(&["--git-dir", remote, "update-ref", "refs/heads/feat", &original]);
    let again = rewrite("Rebased again");
    push_rewrite(&f.runner, &f.ws, "hub", "feat", &rebased, &again)
        .expect_err("a stale lease must not overwrite the branch or yield a receipt");
    assert_eq!(remote_head(), original);

    // A head this workspace never fetched is refused before anything is pushed.
    let runner = ProtectedPublishRunner::new(&f.runner, "3".repeat(40));
    let error = publish_protected(&runner, &ctx, Some(reason), Some(reason)).unwrap_err();
    assert!(error.to_string().contains("jj git fetch"), "{error}");
    assert!(runner.git_calls.borrow().is_empty());
}
