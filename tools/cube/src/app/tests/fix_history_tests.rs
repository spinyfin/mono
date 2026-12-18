use super::*;
use crate::app::fix_history::{push_append, read_policy, validate_rewrite_reason};
use crate::app::tests::support::{ExpectedCommand, FakeRunner};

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
            r#"{"append_only":true}"#,
        ),
        ExpectedCommand::ok(
            cwd.to_path_buf(),
            "/boss",
            &["pr", "status", "--json"],
            r#"{"append_only":false}"#,
        ),
    ]);
    assert!(read_policy(&runner, cwd, "/boss").unwrap());
    assert!(!read_policy(&runner, cwd, "/boss").unwrap());
    runner.assert_exhausted();
    assert!(validate_rewrite_reason(None, "").is_err());
    assert!(validate_rewrite_reason(Some(" "), " ").is_err());
    assert!(validate_rewrite_reason(Some("Resolve merge conflicts"), "Ordinary fix").is_err());
    validate_rewrite_reason(Some("Resolve merge conflicts"), "History: Resolve merge conflicts").unwrap();
}
