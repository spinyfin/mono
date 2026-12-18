//! Collapsing a conflicted ancestor of a resolved `@` before `cube workspace
//! push`, against a real jj repo.
//!
//! A lockfile-only conflict is resolved by rewriting the file at the
//! working-copy child. The rebased PR commit beneath it keeps jj's conflict
//! flag, which a scripted runner cannot show but `jj git push` would reject.

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::checkleft_tests::{CheckleftEnvGuard, write_fake_checkleft};
use super::pr_bookmarks_tests::DeclaredJj;
use super::support::ENV_MUTEX;
use crate::app::errors::{CubeError, Result};
use crate::app::workspace_ops::{
    BookmarkPolicy, JjCtx, LinearizeDecline, LinearizeOutcome, collapse_resolved_ancestors,
    commit_has_blocking_bookmark, workspace_push_at,
};
use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};

struct Repo {
    _dir: TempDir,
    root: PathBuf,
    runner: DeclaredJj,
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("jj-config.toml");
        std::fs::write(
            &config,
            "[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n",
        )
        .unwrap();
        let binary = std::fs::canonicalize(std::env::var("BOSS_JJ_BIN").expect("Bazel must declare BOSS_JJ_BIN"))
            .expect("declared jj binary exists");
        let root = dir.path().join("root");
        let repo = Self {
            _dir: dir,
            root: root.clone(),
            runner: DeclaredJj { binary, config },
        };
        let parent = repo._dir.path().to_path_buf();
        repo.jj(&parent, &["git", "init", "--colocate", root.to_str().unwrap()]);
        repo
    }

    fn jj(&self, cwd: &Path, args: &[&str]) -> String {
        self.runner
            .run(&RealCommandRunner::invocation(cwd, "jj", args))
            .unwrap_or_else(|e| panic!("jj {args:?}: {e}"))
    }

    fn write(&self, name: &str, body: &str) {
        std::fs::write(self.root.join(name), body).unwrap();
    }

    fn conflicted(&self, revset: &str) -> String {
        self.jj(
            &self.root,
            &[
                "log",
                "-r",
                revset,
                "--no-graph",
                "-T",
                r#"if(conflict, commit_id ++ "\n")"#,
            ],
        )
    }

    /// Divergent lockfile edits: `main` and `boss/exec_x` each change the
    /// same line, with `@` still on the clean PR commit.
    fn divergent_lockfile_pr(&self) {
        self.write("Cargo.lock", "version = 1\ndep = \"1.0\"\n");
        self.jj(&self.root, &["describe", "-m", "base"]);
        self.jj(&self.root, &["bookmark", "create", "main", "-r", "@"]);
        self.jj(&self.root, &["new", "main", "-m", "main bumps dep"]);
        self.write("Cargo.lock", "version = 1\ndep = \"1.1\"\n");
        self.jj(&self.root, &["bookmark", "set", "main", "-r", "@"]);
        self.jj(&self.root, &["new", "main-", "-m", "pr bumps dep"]);
        self.write("Cargo.lock", "version = 1\ndep = \"2.0\"\n");
        self.jj(&self.root, &["bookmark", "create", "boss/exec_x", "-r", "@"]);
    }

    /// Rebase the PR onto `main` (the PR commit stays conflicted) and leave
    /// a working-copy child holding the regenerated lockfile.
    fn rebase_pr_and_resolve_at_working_copy(&self, extra_bookmark: Option<&str>) {
        self.jj(&self.root, &["new", "-m", ""]);
        self.jj(&self.root, &["rebase", "-b", "boss/exec_x", "-d", "main"]);
        if let Some(name) = extra_bookmark {
            self.jj(&self.root, &["bookmark", "create", name, "-r", "boss/exec_x"]);
        }
        self.write("Cargo.lock", "version = 1\ndep = \"2.0\"\n");
    }

    /// Base lockfile; `main` and the PR each edit the same line differently,
    /// the PR is rebased onto `main` (leaving the PR commit conflicted), and a
    /// child commit holds the regenerated, conflict-free lockfile.
    fn lockfile_conflict_with_resolved_child(&self, extra_bookmark: Option<&str>) {
        self.divergent_lockfile_pr();
        self.rebase_pr_and_resolve_at_working_copy(extra_bookmark);
    }
}

fn ctx<'a>(repo: &'a Repo) -> JjCtx<'a> {
    JjCtx {
        runner: &repo.runner,
        database_path: None,
        cwd: &repo.root,
    }
}

/// Real jj plus a stub GitHub surface so `workspace_push_at` can drive a
/// local bare remote end to end without talking to github.com.
struct PushFixtureRunner {
    jj: DeclaredJj,
    origin: String,
    build_fails: std::cell::Cell<bool>,
}

impl CommandRunner for PushFixtureRunner {
    fn run(&self, invocation: &CommandInvocation) -> Result<String> {
        if invocation.program == "bazel" {
            if invocation.args[0] == "query" {
                return Ok("//fixture:consumer_test".into());
            }
            return if self.build_fails.get() {
                Err(CubeError::InvalidArgument("resolved consumer fails compilation".into()))
            } else {
                Ok(String::new())
            };
        }
        if invocation.program == "gh" {
            return self.run_gh(invocation);
        }
        if invocation.program == "jj" && invocation.args.first().map(String::as_str) == Some("git") {
            match invocation.args.get(1).map(String::as_str) {
                Some("remote") if invocation.args.get(2).map(String::as_str) == Some("list") => {
                    return Ok("github\tgit@github.com:spinyfin/mono.git\n".into());
                }
                Some("push") => {
                    let mut rewritten = invocation.clone();
                    rewritten.program = self.jj.binary.display().to_string();
                    rewritten
                        .env
                        .push(("JJ_CONFIG".to_string(), self.jj.config.display().to_string()));
                    for arg in rewritten.args.iter_mut() {
                        if arg == "github" {
                            *arg = self.origin.clone();
                        }
                    }
                    return RealCommandRunner.run(&rewritten);
                }
                _ => {}
            }
        }
        self.jj.run(invocation)
    }
}

impl PushFixtureRunner {
    fn run_gh(&self, invocation: &CommandInvocation) -> Result<String> {
        let args: Vec<&str> = invocation.args.iter().map(String::as_str).collect();
        if args.first() == Some(&"api")
            && args.get(1).is_some_and(|path| path.contains("/branches/"))
            && args.get(2) == Some(&"--jq")
        {
            let branch = args[1]
                .split("/branches/")
                .nth(1)
                .ok_or_else(|| CubeError::InvalidArgument("missing branch in gh api path".into()))?;
            let sha = self.jj.run(&RealCommandRunner::invocation(
                &invocation.cwd,
                "jj",
                &["log", "-r", branch, "--no-graph", "-T", "commit_id"],
            ))?;
            return Ok(sha);
        }
        Ok("[]\n".into())
    }
}

fn add_origin_and_publish(repo: &Repo, branches: &[&str]) -> String {
    let origin = repo._dir.path().join("origin.git");
    let git = std::process::Command::new("git")
        .args(["init", "--bare", origin.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(git.status.success(), "{}", String::from_utf8_lossy(&git.stderr));
    repo.jj(
        &repo.root,
        &["git", "remote", "add", "origin", origin.to_str().unwrap()],
    );
    for branch in branches {
        repo.jj(
            &repo.root,
            &["git", "push", "--remote", "origin", "-b", branch, "--allow-new"],
        );
    }
    "origin".to_owned()
}

#[test]
fn resolved_lockfile_child_with_legacy_pr_pointer_pushes_only_after_gate_passes() {
    let repo = Repo::new();
    repo.divergent_lockfile_pr();
    repo.jj(
        &repo.root,
        &["bookmark", "create", "boss-recovery/exec_x", "-r", "boss/exec_x"],
    );
    // Older cube versions maintained this local-only pointer. It is not a
    // published branch or a stacked PR boundary, but follows the rebase.
    repo.jj(&repo.root, &["bookmark", "create", "pr/9", "-r", "boss/exec_x"]);
    let origin = add_origin_and_publish(&repo, &["main", "boss/exec_x"]);
    let remote_before = repo.jj(
        &repo.root,
        &["log", "-r", "boss/exec_x@origin", "--no-graph", "-T", "commit_id"],
    );
    repo.rebase_pr_and_resolve_at_working_copy(None);
    assert!(
        !repo.conflicted("main..@").trim().is_empty(),
        "fixture must start with a conflicted PR commit under the resolved child"
    );
    assert!(repo.conflicted("@").trim().is_empty(), "child is already resolved");
    std::fs::write(repo.root.join("MODULE.bazel"), "").unwrap();
    let tree_before = repo.jj(&repo.root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let runner = PushFixtureRunner {
        jj: DeclaredJj {
            binary: repo.runner.binary.clone(),
            config: repo.runner.config.clone(),
        },
        origin,
        build_fails: std::cell::Cell::new(true),
    };
    let _lock = ENV_MUTEX.lock().unwrap();
    let _env = CheckleftEnvGuard {
        orig_cube_bin: std::env::var_os("CUBE_CHECKLEFT_BIN"),
    };
    let gate_root = repo._dir.path().join("gate");
    write_fake_checkleft(&gate_root, 1, "resolution gate refused");
    unsafe {
        std::env::set_var("CUBE_CHECKLEFT_BIN", gate_root.join("bin/checkleft"));
    }
    let refused = workspace_push_at(repo.root.clone(), None, &runner, Some("boss/exec_x".into()), Some(9))
        .expect_err("a failed gate must prevent the push");
    assert!(refused.to_string().contains("resolution gate refused"), "{refused}");
    assert_eq!(
        repo.jj(
            &repo.root,
            &["log", "-r", "boss/exec_x@origin", "--no-graph", "-T", "commit_id"]
        ),
        remote_before
    );
    write_fake_checkleft(&gate_root, 0, "resolution gate passed");
    let refused = workspace_push_at(repo.root.clone(), None, &runner, Some("boss/exec_x".into()), Some(9))
        .expect_err("a failed compile gate must prevent the push even when checkleft passes");
    assert!(
        refused.to_string().contains("resolved consumer fails compilation"),
        "{refused}"
    );
    assert_eq!(
        repo.jj(
            &repo.root,
            &["log", "-r", "boss/exec_x@origin", "--no-graph", "-T", "commit_id"]
        ),
        remote_before
    );
    runner.build_fails.set(false);
    let result = workspace_push_at(repo.root.clone(), None, &runner, Some("boss/exec_x".into()), Some(9))
        .expect("resolved history must push");
    assert_eq!(result.payload["status"], "pushed");
    assert_eq!(result.payload["pushed"], true);

    assert!(
        repo.conflicted("main..@").trim().is_empty(),
        "no conflicted commit may remain in the range jj would push"
    );
    let drift = repo.jj(
        &repo.root,
        &["diff", "--from", tree_before.trim(), "--to", "@", "--summary"],
    );
    assert!(
        drift.trim().is_empty(),
        "collapse must preserve the resolved tree: {drift}"
    );
    let lock = std::fs::read_to_string(repo.root.join("Cargo.lock")).unwrap();
    assert_eq!(lock.trim_end(), "version = 1\ndep = \"2.0\"");
    assert!(
        repo.conflicted("boss/exec_x@origin").trim().is_empty(),
        "the remote branch must not contain a conflicted commit"
    );
    let remote_lock = repo.jj(&repo.root, &["file", "show", "-r", "boss/exec_x@origin", "Cargo.lock"]);
    assert_eq!(remote_lock.trim_end(), "version = 1\ndep = \"2.0\"");
    let description = repo.jj(
        &repo.root,
        &["log", "-r", "boss/exec_x", "--no-graph", "-T", "description"],
    );
    assert!(
        description.contains("Resolve merge conflict on PR #9"),
        "pushed head must keep the resolve-conflict title: {description}"
    );
    assert!(
        description.contains("Conflicted ancestors collapsed into this resolution"),
        "collapse header must describe a verified resolution, not replay-only: {description}"
    );
    assert!(
        !description.contains("Collapsed replay-only"),
        "push-path collapse must not claim the ancestors were replay-only: {description}"
    );
}

#[test]
fn published_branch_on_conflicted_ancestor_blocks_collapse() {
    let repo = Repo::new();
    repo.lockfile_conflict_with_resolved_child(Some("stacked-feature"));

    let outcome = collapse_resolved_ancestors(&ctx(&repo), "boss/exec_x").expect("decline is not an error");
    assert_eq!(
        outcome,
        LinearizeOutcome::Declined(LinearizeDecline::BookmarkedAncestor),
        "a published branch bookmark must be what blocked the collapse"
    );
    assert!(
        !repo.conflicted("main..@").trim().is_empty(),
        "a stacked-PR boundary must not be rewritten"
    );
}

#[test]
fn bookkeeping_pointers_are_not_stack_boundaries_but_a_published_branch_is() {
    let recovery_repo = Repo::new();
    recovery_repo.lockfile_conflict_with_resolved_child(Some("boss-recovery/x"));
    let recovery_ctx = ctx(&recovery_repo);
    let conflicted = recovery_repo.conflicted("main..@");
    let ancestor = conflicted.lines().next().expect("conflicted ancestor").trim();
    assert!(
        !commit_has_blocking_bookmark(&recovery_ctx, ancestor, BookmarkPolicy::PushBranch("boss/exec_x")).unwrap(),
        "boss-recovery/ bookmarks are engine pointers, not stack boundaries"
    );

    let published_repo = Repo::new();
    published_repo.lockfile_conflict_with_resolved_child(Some("stacked-feature"));
    let published_ctx = ctx(&published_repo);
    let conflicted = published_repo.conflicted("main..@");
    let ancestor = conflicted.lines().next().expect("conflicted ancestor").trim();
    assert!(
        commit_has_blocking_bookmark(&published_ctx, ancestor, BookmarkPolicy::PushBranch("boss/exec_x")).unwrap(),
        "a published branch bookmark on a conflicted ancestor is a stack boundary"
    );

    let legacy_repo = Repo::new();
    legacy_repo.lockfile_conflict_with_resolved_child(Some("pr/9"));
    let legacy_ctx = ctx(&legacy_repo);
    let conflicted = legacy_repo.conflicted("main..@");
    let ancestor = conflicted.lines().next().expect("conflicted ancestor").trim();
    assert!(
        !commit_has_blocking_bookmark(&legacy_ctx, ancestor, BookmarkPolicy::PushBranch("boss/exec_x")).unwrap(),
        "obsolete pr/<n> aliases are local bookkeeping, never published branches"
    );
    // The fixture also leaves the PR's own branch bookmark on the ancestor, which
    // `Strict` (unlike `PushBranch`) rightly treats as a stack boundary; drop it
    // so only the legacy alias remains.
    legacy_repo.jj(&legacy_repo.root, &["bookmark", "delete", "boss/exec_x"]);
    assert!(
        !commit_has_blocking_bookmark(&legacy_ctx, ancestor, BookmarkPolicy::Strict).unwrap(),
        "rebase-time collapse uses the same bookkeeping classification as push"
    );

    let preserved_repo = Repo::new();
    preserved_repo.lockfile_conflict_with_resolved_child(Some("preserved/x"));
    let preserved_ctx = ctx(&preserved_repo);
    let conflicted = preserved_repo.conflicted("main..@");
    let ancestor = conflicted.lines().next().expect("conflicted ancestor").trim();
    assert!(
        !commit_has_blocking_bookmark(&preserved_ctx, ancestor, BookmarkPolicy::PushBranch("boss/exec_x")).unwrap(),
        "preserved/ bookmarks are engine pointers, not stack boundaries"
    );
}

#[test]
fn remote_only_parent_pr_branch_is_a_stack_boundary() {
    let repo = Repo::new();
    repo.lockfile_conflict_with_resolved_child(None);
    let conflicted = repo.conflicted("main..@");
    let ancestor = conflicted
        .lines()
        .next()
        .expect("conflicted ancestor")
        .trim()
        .to_owned();
    let origin = repo._dir.path().join("origin.git");
    let git = std::process::Command::new("git")
        .args(["init", "--bare", origin.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(git.status.success(), "{}", String::from_utf8_lossy(&git.stderr));
    repo.jj(
        &repo.root,
        &["git", "remote", "add", "origin", origin.to_str().unwrap()],
    );
    // jj refuses to push a conflicted commit. Git will still transfer the
    // object so the parent-PR ref can exist only on the remote — the shape
    // cube sees after fetching a stacked parent it never bookmarked locally.
    let planted = std::process::Command::new("git")
        .args([
            "-C",
            repo.root.to_str().unwrap(),
            "push",
            origin.to_str().unwrap(),
            &format!("{ancestor}:refs/heads/stacked-feature"),
        ])
        .output()
        .expect("git push parent-PR ref");
    assert!(
        planted.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&planted.stdout),
        String::from_utf8_lossy(&planted.stderr)
    );
    repo.jj(&repo.root, &["bookmark", "forget", "boss/exec_x"]);
    repo.jj(&repo.root, &["git", "fetch", "--remote", "origin"]);

    let collapse_ctx = ctx(&repo);
    assert!(
        commit_has_blocking_bookmark(&collapse_ctx, &ancestor, BookmarkPolicy::Strict).unwrap(),
        "a fetched parent-PR branch with no local bookmark must still block rebase-time collapse"
    );
    assert!(
        commit_has_blocking_bookmark(&collapse_ctx, &ancestor, BookmarkPolicy::PushBranch("boss/exec_x")).unwrap(),
        "push-time collapse uses the same remote-inclusive listing"
    );
}

fn conflicted_ancestor(repo: &Repo) -> String {
    repo.conflicted("main..@")
        .lines()
        .next()
        .expect("conflicted ancestor")
        .trim()
        .to_owned()
}

#[test]
fn several_bookmarks_on_one_commit_are_classified_name_by_name() {
    // The push branch alongside bookkeeping aliases: the fixture already puts
    // `boss/exec_x` on the ancestor, so adding aliases yields one commit with
    // several local names, which jj would otherwise render on a single line.
    let aliased = Repo::new();
    aliased.lockfile_conflict_with_resolved_child(Some("pr/9"));
    let ancestor = conflicted_ancestor(&aliased);
    aliased.jj(
        &aliased.root,
        &["bookmark", "create", "boss-recovery/x", "-r", &ancestor],
    );
    assert!(
        !commit_has_blocking_bookmark(&ctx(&aliased), &ancestor, BookmarkPolicy::PushBranch("boss/exec_x")).unwrap(),
        "push branch plus bookkeeping aliases on one commit is not a stack boundary"
    );
    assert!(
        commit_has_blocking_bookmark(&ctx(&aliased), &ancestor, BookmarkPolicy::Strict).unwrap(),
        "Strict still treats the PR's own branch as a boundary"
    );
    aliased.jj(&aliased.root, &["bookmark", "delete", "boss/exec_x"]);
    assert!(
        !commit_has_blocking_bookmark(&ctx(&aliased), &ancestor, BookmarkPolicy::Strict).unwrap(),
        "several bookkeeping aliases alone are never a boundary"
    );

    // A recovery pointer must not hide a real parent branch on the same commit.
    let hidden = Repo::new();
    hidden.lockfile_conflict_with_resolved_child(Some("boss-recovery/x"));
    let ancestor = conflicted_ancestor(&hidden);
    hidden.jj(
        &hidden.root,
        &["bookmark", "create", "stacked-feature", "-r", &ancestor],
    );
    for policy in [BookmarkPolicy::Strict, BookmarkPolicy::PushBranch("boss/exec_x")] {
        assert!(
            commit_has_blocking_bookmark(&ctx(&hidden), &ancestor, policy).unwrap(),
            "a parent branch sharing a commit with a recovery pointer is still a boundary"
        );
    }
}

/// A branch published by someone else and only fetched here: `boss/exec_x@github`
/// exists but is untracked, as jj leaves every newly fetched remote bookmark.
/// The returned runner pushes for real to that remote.
fn untracked_published_branch() -> (Repo, PushFixtureRunner) {
    let repo = Repo::new();
    repo.write("a.txt", "a\n");
    repo.jj(&repo.root, &["describe", "-m", "published work"]);
    repo.jj(&repo.root, &["bookmark", "create", "boss/exec_x", "-r", "@"]);
    add_origin_and_publish(&repo, &["boss/exec_x"]);
    repo.jj(&repo.root, &["git", "remote", "rename", "origin", "github"]);
    repo.jj(&repo.root, &["bookmark", "untrack", "boss/exec_x@github"]);
    let runner = PushFixtureRunner {
        jj: repo.runner.clone(),
        origin: "github".to_owned(),
        build_fails: std::cell::Cell::new(false),
    };
    (repo, runner)
}

fn commit_id(repo: &Repo, revset: &str) -> String {
    repo.jj(&repo.root, &["log", "-r", revset, "--no-graph", "-T", "commit_id"])
}

#[test]
fn workspace_push_tracks_an_untracked_remote_bookmark_then_pushes() {
    let _lock = ENV_MUTEX.lock().unwrap();
    let _checkleft = CheckleftEnvGuard::with_gate_disabled();
    let (repo, runner) = untracked_published_branch();
    repo.jj(&repo.root, &["new", "boss/exec_x", "-m", "follow-up"]);
    repo.write("b.txt", "b\n");
    repo.jj(&repo.root, &["bookmark", "set", "boss/exec_x", "-r", "@"]);
    let refused = runner
        .run(&RealCommandRunner::invocation(
            &repo.root,
            "jj",
            &["git", "push", "-b", "boss/exec_x", "--remote", "github"],
        ))
        .expect_err("precondition: jj refuses to push over an untracked remote bookmark");
    assert!(
        refused.to_string().contains("Non-tracking remote bookmark"),
        "{refused}"
    );

    workspace_push_at(repo.root.clone(), None, &runner, Some("boss/exec_x".into()), Some(9)).expect("push");

    assert_eq!(commit_id(&repo, "boss/exec_x@github"), commit_id(&repo, "@"));
}

#[test]
fn workspace_push_fails_loudly_when_tracking_conflicts() {
    let _lock = ENV_MUTEX.lock().unwrap();
    let _checkleft = CheckleftEnvGuard::with_gate_disabled();
    let (repo, runner) = untracked_published_branch();
    let published = commit_id(&repo, "boss/exec_x@github");
    repo.jj(&repo.root, &["new", "root()", "-m", "unrelated rewrite"]);
    repo.write("c.txt", "c\n");

    for _ in 0..2 {
        let error = workspace_push_at(repo.root.clone(), None, &runner, Some("boss/exec_x".into()), Some(9))
            .expect_err("diverged branches must not be pushed, even on retry");

        assert!(error.to_string().contains("conflicted"), "{error}");
        assert!(error.to_string().contains("into `@`"), "{error}");
        assert_eq!(commit_id(&repo, "boss/exec_x@github"), published);
    }
}

#[test]
fn tracking_refuses_a_remote_ahead_of_local_even_on_retry() {
    let _lock = ENV_MUTEX.lock().unwrap();
    let _checkleft = CheckleftEnvGuard::with_gate_disabled();
    let (repo, runner) = untracked_published_branch();
    let local = commit_id(&repo, "boss/exec_x");
    // Publish from a second workspace, leaving this workspace at the older
    // revision without editing an immutable published ancestor.
    let publisher = repo._dir.path().join("publisher");
    repo.jj(
        &repo.root,
        &["workspace", "add", "-r", "boss/exec_x", publisher.to_str().unwrap()],
    );
    repo.jj(&publisher, &["describe", "-m", "remote follow-up"]);
    std::fs::write(publisher.join("remote.txt"), "remote work\n").unwrap();
    repo.jj(&publisher, &["bookmark", "set", "boss/exec_x", "-r", "@"]);
    repo.jj(&publisher, &["bookmark", "track", "boss/exec_x@github"]);
    repo.jj(&publisher, &["git", "push", "-b", "boss/exec_x", "--remote", "github"]);
    repo.jj(&publisher, &["bookmark", "untrack", "boss/exec_x@github"]);
    let published = commit_id(&repo, "boss/exec_x@github");

    repo.jj(
        &repo.root,
        &[
            "bookmark",
            "set",
            "boss/exec_x",
            "-r",
            &local,
            "--allow-backwards",
            "--ignore-working-copy",
        ],
    );
    for _ in 0..2 {
        let error = crate::app::jj::track_untracked_remote_bookmark(&runner, &repo.root, "boss/exec_x", "github")
            .expect_err("tracking must not substitute the remote head for the checked local revision");

        assert!(error.to_string().contains("is ahead"), "{error}");
        assert_eq!(commit_id(&repo, "boss/exec_x@github"), published);
        assert_eq!(commit_id(&repo, "boss/exec_x"), local);
    }
}
