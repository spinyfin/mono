//! Publication must update jj's view even in a non-colocated workspace.
use super::*;
use crate::app::fix_history::push_append;
use crate::app::tests::support::{ExpectedCommand, FakeRunner};

fn add_origin(f: &Fixture) {
    let remote = f._dir.path().join("remote");
    f.jj(f._dir.path(), &["git", "init", remote.to_str().unwrap()]);
    f.jj(
        &f.ws,
        &[
            "git",
            "remote",
            "add",
            "origin",
            remote.join(".jj/repo/store/git").to_str().unwrap(),
        ],
    );
}

#[test]
fn append_publication_updates_pushed_head_on_first_push_and_after_stale_tracking() {
    let f = Fixture::new();
    add_origin(&f);
    f.jj(&f.ws, &["edit", "feat"]);
    let first = f.commit("@");
    assert!(f.commit("remote_bookmarks()").is_empty());
    push_append(&f.runner, &f.ws, "origin", "feat", &first).unwrap();
    assert_eq!(f.commit("feat@origin"), first);
    assert_eq!(f.commit("latest(remote_bookmarks() & ::@)"), first);

    f.jj(&f.ws, &["new", "-m", "Append review fix"]);
    std::fs::write(f.ws.join("fix.txt"), "fix\n").unwrap();
    f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@"]);
    let second = f.commit("@");
    assert_eq!(f.commit("feat@origin"), first, "tracking is stale before publication");
    push_append(&f.runner, &f.ws, "origin", "feat", &second).unwrap();
    assert_eq!(f.commit("feat@origin"), second);
    assert_eq!(f.commit("latest(remote_bookmarks() & ::@)"), second);
    assert_eq!(f.commit("feat"), second, "import must preserve the published bookmark");
    // jj may create an empty child when the published commit becomes immutable.
    if f.commit("@") != second {
        assert_eq!(f.commit("@-"), second);
        assert_eq!(f.jj(&f.ws, &["log", "-r", "@", "--no-graph", "-T", "empty"]), "true");
    }

    // A worker still on the previous commit must not claim the new pushed tip.
    f.jj(&f.ws, &["new", &first, "-m", "Older workspace"]);
    assert_ne!(f.commit("latest(remote_bookmarks() & ::@)"), second);
}

#[test]
fn sibling_import_explains_why_a_stale_head_can_recover_between_reads() {
    let f = Fixture::new();
    add_origin(&f);
    f.jj(&f.ws, &["edit", "feat"]);
    let first = f.commit("@");
    // The ordinary create/update path uses jj push and already imports refs.
    f.jj(
        &f.ws,
        &["git", "push", "-b", "feat", "--remote", "origin", "--allow-new"],
    );
    assert_eq!(f.commit("latest(remote_bookmarks() & ::@)"), first);
    f.jj(&f.ws, &["new", "-m", "Append fix"]);
    std::fs::write(f.ws.join("fix.txt"), "fix\n").unwrap();
    f.jj(&f.ws, &["bookmark", "set", "feat", "-r", "@"]);
    let second = f.commit("@");
    let git_dir = crate::app::pr_head::store_git_dir(&f.ws).unwrap();
    // Reproduce the old path: Git updated the ref, with no explicit jj import.
    RealCommandRunner
        .run(&RealCommandRunner::invocation(
            &f.ws,
            "git",
            &[
                "--git-dir",
                git_dir.to_str().unwrap(),
                "push",
                "--porcelain",
                "--no-force",
                "origin",
                &format!("{second}:refs/heads/feat"),
            ],
        ))
        .unwrap();
    assert_eq!(f.commit("latest(remote_bookmarks() & ::@)"), first);
    assert_eq!(
        f.commit("latest(remote_bookmarks() & ::@)"),
        first,
        "retry alone cannot import"
    );
    f.root_write();
    assert_eq!(f.commit("latest(remote_bookmarks() & ::@)"), second);
}

#[test]
fn failed_import_cannot_report_publication_success() {
    let f = Fixture::new();
    let git_dir = crate::app::pr_head::store_git_dir(&f.ws).unwrap();
    let runner = FakeRunner::new(vec![
        ExpectedCommand::ok(
            f.ws.clone(),
            "git",
            &[
                "--git-dir",
                git_dir.to_str().unwrap(),
                "push",
                "--porcelain",
                "--no-force",
                "origin",
                "deadbeef:refs/heads/feat",
            ],
            "",
        ),
        ExpectedCommand {
            cwd: f.ws.clone(),
            program: "jj".into(),
            args: ["git", "import", "--ignore-working-copy"].map(str::to_owned).to_vec(),
            result: Err(CubeError::InvalidArgument("import failed".into())),
            creates_dir: None,
            duration: std::time::Duration::ZERO,
        },
    ]);
    let error = push_append(&runner, &f.ws, "origin", "feat", "deadbeef").unwrap_err();
    assert!(error.to_string().contains("Git push succeeded, but importing"));
    runner.assert_exhausted();
}
