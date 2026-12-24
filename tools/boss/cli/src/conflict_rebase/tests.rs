//! Real-jj coverage for the rebase conflict walk. The resolvers are fakes
//! registered in an otherwise empty [`ResolverRegistry`], so no test needs
//! Bazel or Cargo; the jj is the one Bazel declares in `BOSS_JJ_BIN`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use boss_deterministic_resolvers::{
    ConflictClass, ConflictedFile, DeterministicResolver, ResolveOutcome, ResolverRegistry,
};
use boss_engine_test_git::jj::JjRepo;

use super::*;

const LOCK: &str = "app.lock";
const CODE: &str = "code.txt";

#[tokio::test]
async fn engine_rules_resolve_a_path_without_a_builtin_resolver() {
    let repo = Rebased::new(&[&[(CODE, "branch\n")]], &[(CODE, "upstream\n")]);
    let rules = boss_protocol::ConflictRulesView {
        recipes: vec![boss_protocol::ConflictRecipeView {
            name: "generated code".into(),
            glob: CODE.into(),
            resolve_command: vec!["sh".into(), "-c".into(), "printf 'generated\\n' > code.txt".into()],
            verify_command: None,
            workdir: None,
        }],
        keep_both: Vec::new(),
        ..Default::default()
    };
    let response = FrontendEvent::ConflictRulesResult {
        rules,
        repair_divergence: true,
    };
    let (registry, repair) = registry_from_response("main", response).unwrap();
    let resolution = resolve_rebase_conflicts(&repo.workspace, "main", &registry, repair)
        .await
        .unwrap();
    assert_eq!(paths(&resolution.resolved), [CODE]);
    assert!(resolution.remaining.is_empty());
    assert_eq!(repo.read(CODE), "generated\n");
}

/// What the fake lockfile resolver does when asked.
#[derive(Clone, Copy)]
enum Behaviour {
    /// Write the regenerated lockfile and report it resolved.
    Regenerate,
    /// Regenerate on the first call, then overwrite the file and fail.
    FailOnSecondCall,
    /// Overwrite the file, then decline.
    ScribbleThenDecline,
    /// Remove the file and report it resolved.
    Delete,
    /// Never return, so the run can be dropped part way.
    Hang,
}

struct FakeLockResolver {
    behaviour: Behaviour,
    calls: AtomicUsize,
}

#[async_trait]
impl DeterministicResolver for FakeLockResolver {
    fn class(&self) -> ConflictClass {
        ConflictClass::BazelModuleLock
    }

    fn applies_to(&self, file: &ConflictedFile) -> bool {
        file.path == LOCK
    }

    async fn resolve(&self, workspace_path: &Path, file: &ConflictedFile) -> ResolveOutcome {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let path = workspace_path.join(&file.path);
        let resolved = || ResolveOutcome::Resolved {
            summary: "regenerated".to_owned(),
        };
        match self.behaviour {
            Behaviour::Regenerate => {
                std::fs::write(path, format!("regenerated {call}\n")).unwrap();
                resolved()
            }
            Behaviour::FailOnSecondCall if call == 0 => {
                std::fs::write(path, "regenerated 0\n").unwrap();
                resolved()
            }
            Behaviour::FailOnSecondCall => {
                std::fs::write(path, "half written\n").unwrap();
                ResolveOutcome::Failed {
                    reason: "the regeneration command exited 1".to_owned(),
                }
            }
            Behaviour::ScribbleThenDecline => {
                std::fs::write(path, "seeded from the base\n").unwrap();
                ResolveOutcome::Declined {
                    reason: "the command did not regenerate it".to_owned(),
                }
            }
            Behaviour::Hang => std::future::pending().await,
            Behaviour::Delete => {
                std::fs::remove_file(path).unwrap();
                resolved()
            }
        }
    }
}

fn registry(behaviour: Behaviour) -> ResolverRegistry {
    let mut registry = ResolverRegistry::empty();
    registry.register(Box::new(FakeLockResolver {
        behaviour,
        calls: AtomicUsize::new(0),
    }));
    registry
}

/// A worker workspace whose branch has just been rebased onto a `main` that
/// moved underneath it.
struct Rebased {
    _root: tempfile::TempDir,
    workspace: PathBuf,
}

impl Rebased {
    /// `commits` are the branch's commits, oldest first, each a list of
    /// `(path, content)`. Upstream then changes `upstream` on `main`, and
    /// the branch is rebased onto it. Every path starts as `base\n`.
    fn new(commits: &[&[(&str, &str)]], upstream: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = JjRepo::new(root.path()).worker;
        let jj = |args: &[&str]| JjRepo::run(&workspace, args);
        let write = |files: &[(&str, &str)]| {
            for (path, content) in files {
                std::fs::write(workspace.join(path), content).unwrap();
            }
        };

        write(&[(LOCK, "base\n"), (CODE, "base\n")]);
        jj(&["commit", "-m", "seed"]);
        jj(&["bookmark", "set", "main", "-r", "@-"]);
        for (index, files) in commits.iter().enumerate() {
            write(files);
            jj(&["describe", "-m", &format!("branch commit {index}")]);
            if index + 1 < commits.len() {
                jj(&["new"]);
            }
        }
        let tip = jj(&["log", "-r", "@", "--no-graph", "-T", "change_id"]);

        jj(&["new", "main", "-m", "upstream"]);
        write(upstream);
        jj(&["bookmark", "set", "main", "-r", "@"]);
        jj(&["edit", tip.trim()]);
        jj(&["rebase", "-b", "@", "-d", "main"]);
        Self { _root: root, workspace }
    }

    fn jj(&self, args: &[&str]) -> String {
        JjRepo::run(&self.workspace, args)
    }

    fn working_copy(&self, template: &str) -> String {
        self.jj(&["log", "-r", "@", "--no-graph", "-T", template])
            .trim()
            .to_owned()
    }

    /// Descriptions of the commits on the branch that are still conflicted.
    fn conflicted_commits(&self) -> Vec<String> {
        self.jj(&[
            "log",
            "-r",
            "(main..@) & conflicts()",
            "--reversed",
            "--no-graph",
            "-T",
            "description.first_line() ++ \"\\n\"",
        ])
        .lines()
        .map(str::to_owned)
        .collect()
    }

    fn read(&self, path: &str) -> String {
        // Reading the file through jj first materializes the working copy.
        self.jj(&["status"]);
        std::fs::read_to_string(self.workspace.join(path)).unwrap()
    }

    async fn resolve(&self, behaviour: Behaviour) -> Result<Resolution, ResolutionFailure> {
        resolve_rebase_conflicts(&self.workspace, "main", &registry(behaviour), true).await
    }
}

fn paths(resolved: &[ResolvedConflict]) -> Vec<&str> {
    resolved.iter().map(|file| file.path.as_str()).collect()
}

#[tokio::test]
async fn lockfile_only_conflict_resolves_with_no_edit_by_the_worker() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    assert_eq!(repo.conflicted_commits(), ["branch commit 0"]);
    let change = repo.working_copy("change_id");

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    assert_eq!(paths(&resolution.resolved), [LOCK]);
    assert_eq!(resolution.resolved[0].resolver, "bazel_module_lock");
    assert_eq!(resolution.resolved[0].change_id, change);
    assert!(resolution.remaining.is_empty());
    assert!(repo.conflicted_commits().is_empty());
    assert_eq!(repo.read(LOCK), "regenerated 0\n");
    assert_eq!(repo.working_copy("change_id"), change, "the working copy must not move");
}

#[tokio::test]
async fn a_stack_is_resolved_from_the_destination_upward() {
    // Both branch commits change the lockfile, so resolving the first leaves
    // the second conflicted again: each needs its own regeneration.
    let repo = Rebased::new(
        &[&[(LOCK, "branch one\n")], &[(LOCK, "branch two\n"), (CODE, "branch\n")]],
        &[(LOCK, "upstream\n")],
    );
    assert_eq!(repo.conflicted_commits(), ["branch commit 0", "branch commit 1"]);
    let change = repo.working_copy("change_id");

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    assert_eq!(paths(&resolution.resolved), [LOCK, LOCK]);
    assert_ne!(resolution.resolved[0].change_id, resolution.resolved[1].change_id);
    assert_eq!(resolution.resolved[1].change_id, change);
    assert!(repo.conflicted_commits().is_empty(), "no commit may stay conflicted");
    assert_eq!(repo.working_copy("change_id"), change);
    assert_eq!(repo.read(LOCK), "regenerated 1\n");
    assert_eq!(repo.read(CODE), "branch\n", "the branch's own edit survives");
}

#[tokio::test]
async fn mixed_conflict_resolves_the_lockfile_and_leaves_the_real_conflict() {
    let repo = Rebased::new(
        &[&[(LOCK, "branch\n"), (CODE, "branch\n")]],
        &[(LOCK, "upstream\n"), (CODE, "upstream\n")],
    );

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    assert_eq!(paths(&resolution.resolved), [LOCK]);
    assert_eq!(resolution.remaining.len(), 1);
    assert!(
        !should_record(&resolution),
        "a mixed result must not be recorded as retired"
    );
    assert_eq!(resolution.remaining[0].path, CODE);
    assert!(resolution.remaining[0].reason.contains("no registered resolver"));
    assert_eq!(repo.read(LOCK), "regenerated 0\n");
    assert!(
        repo.read(CODE).contains("<<<<<<<"),
        "the real conflict is left as jj wrote it"
    );
    let listed = repo.jj(&["resolve", "--list", "-r", "@"]);
    assert!(listed.contains(CODE) && !listed.contains(LOCK), "{listed}");
}

#[tokio::test]
async fn a_resolver_failure_stops_loudly_and_changes_nothing() {
    let repo = Rebased::new(
        &[&[(LOCK, "branch one\n")], &[(LOCK, "branch two\n")]],
        &[(LOCK, "upstream\n")],
    );
    let change = repo.working_copy("change_id");
    let commit = repo.working_copy("commit_id");
    let conflicted = repo.read(LOCK);
    assert!(conflicted.contains("<<<<<<<"));

    // The first commit resolves, the second fails: the first must be undone.
    let failure = repo.resolve(Behaviour::FailOnSecondCall).await.unwrap_err();

    assert!(
        failure.reason.contains("the regeneration command exited 1"),
        "{}",
        failure.reason
    );
    assert!(failure.reason.contains(LOCK), "{}", failure.reason);
    failure.rollback.expect("the rollback itself must succeed");
    assert_eq!(repo.conflicted_commits(), ["branch commit 0", "branch commit 1"]);
    assert_eq!(repo.working_copy("change_id"), change);
    assert_eq!(repo.read(LOCK), conflicted);
    assert_eq!(
        repo.jj(&["diff", "--from", &commit, "--to", "@", "--summary"]),
        "",
        "the working copy's tree must be exactly what the rebase left"
    );
}

#[tokio::test]
async fn a_resolver_that_declines_after_touching_the_file_leaves_the_conflict() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    let conflicted = repo.read(LOCK);

    let resolution = repo.resolve(Behaviour::ScribbleThenDecline).await.unwrap();

    assert!(resolution.resolved.is_empty());
    assert_eq!(resolution.remaining.len(), 1);
    assert_eq!(resolution.remaining[0].reason, "the command did not regenerate it");
    assert_eq!(repo.conflicted_commits(), ["branch commit 0"]);
    assert_eq!(
        repo.read(LOCK),
        conflicted,
        "a declined file must not keep the resolver's scribble"
    );
}

#[tokio::test]
async fn a_resolution_that_removes_a_file_trips_the_deletion_tripwire() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    let conflicted = repo.read(LOCK);

    let failure = repo.resolve(Behaviour::Delete).await.unwrap_err();

    assert!(failure.reason.contains("deletion tripwire"), "{}", failure.reason);
    failure.rollback.expect("the rollback itself must succeed");
    assert_eq!(repo.conflicted_commits(), ["branch commit 0"]);
    assert_eq!(repo.read(LOCK), conflicted);
}

#[tokio::test]
async fn an_empty_working_copy_above_the_conflict_is_restored() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")], &[]], &[(LOCK, "upstream\n")]);
    // The tip commit is described; put a bare `jj new` commit on top of it.
    repo.jj(&["new"]);
    assert_eq!(repo.working_copy("empty ++ \"/\" ++ description"), "true/");

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    assert_eq!(paths(&resolution.resolved), [LOCK]);
    assert!(repo.conflicted_commits().is_empty());
    assert_eq!(repo.working_copy("empty ++ \"/\" ++ description"), "true/");
    assert_eq!(
        repo.jj(&["log", "-r", "@-", "--no-graph", "-T", "description.first_line()"]),
        "branch commit 1"
    );
    assert_eq!(repo.read(LOCK), "regenerated 0\n");
}

#[tokio::test]
async fn a_branch_with_no_conflicts_is_left_alone() {
    let repo = Rebased::new(&[&[(CODE, "branch\n")]], &[(LOCK, "upstream\n")]);
    let commit = repo.working_copy("commit_id");

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    assert_eq!(resolution, Resolution::default());
    assert_eq!(repo.working_copy("commit_id"), commit);
}

#[test]
fn conflicted_path_strips_the_conflict_description() {
    assert_eq!(conflicted_path("Cargo.lock    2-sided conflict"), Some("Cargo.lock"));
    assert_eq!(
        conflicted_path("dir with space/a.rs    3-sided conflict including 1 deletion"),
        Some("dir with space/a.rs")
    );
    assert_eq!(conflicted_path("Cargo.lock"), None);
}

#[tokio::test]
async fn an_initially_clean_child_is_checked_after_its_parent_resolves() {
    let repo = Rebased::new(
        &[&[(LOCK, "branch one\n")], &[(LOCK, "branch two\n")]],
        &[(LOCK, "upstream\n")],
    );
    // The child carries an explicit resolution of the parent's conflict.
    std::fs::write(repo.workspace.join(LOCK), "child resolution\n").unwrap();
    repo.jj(&["status"]);
    assert_eq!(repo.conflicted_commits(), ["branch commit 0"]);

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    assert_eq!(paths(&resolution.resolved), [LOCK, LOCK]);
    assert!(resolution.remaining.is_empty());
    assert!(repo.conflicted_commits().is_empty());
    assert_eq!(repo.read(LOCK), "regenerated 1\n");
}

#[tokio::test]
async fn a_subdirectory_uses_workspace_relative_paths_and_restores_strays() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    let subdir = repo.workspace.join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    let conflicted = repo.read(LOCK);

    let declined = resolve_rebase_conflicts(&subdir, "main", &registry(Behaviour::ScribbleThenDecline), true)
        .await
        .unwrap();
    assert_eq!(declined.remaining[0].path, LOCK);
    assert_eq!(repo.read(LOCK), conflicted);

    let resolved = resolve_rebase_conflicts(&subdir, "main", &registry(Behaviour::Regenerate), true)
        .await
        .unwrap();
    assert_eq!(paths(&resolved.resolved), [LOCK]);
    assert!(resolved.remaining.is_empty());
    assert_eq!(repo.read(LOCK), "regenerated 0\n");
}

#[tokio::test]
async fn off_branch_divergence_does_not_prevent_resolution_or_rollback() {
    let repo = Rebased::new(
        &[&[(LOCK, "branch one\n")], &[(LOCK, "branch two\n")]],
        &[(LOCK, "upstream\n")],
    );
    let change = repo.working_copy("change_id");
    let old = repo.working_copy("commit_id");
    repo.jj(&["describe", "-m", "branch tip"]);
    let tip = repo.working_copy("commit_id");
    // Make the hidden predecessor visible on a separate branch.
    repo.jj(&["new", &old, "-m", "off branch"]);
    repo.jj(&["bookmark", "set", "off-branch", "-r", "@"]);
    repo.jj(&["edit", &tip]);
    assert_eq!(
        repo.jj(&[
            "log",
            "-r",
            &format!("present({change})"),
            "--no-graph",
            "-T",
            "commit_id ++ \"\\n\""
        ])
        .lines()
        .count(),
        2
    );

    let failure = repo.resolve(Behaviour::FailOnSecondCall).await.unwrap_err();
    assert!(failure.reason.contains("the regeneration command exited 1"));
    failure.rollback.unwrap();
    assert_eq!(repo.working_copy("change_id"), change);
    assert_eq!(repo.working_copy("description.first_line()"), "branch tip");
    assert_eq!(
        repo.jj(&["diff", "--from", &tip, "--to", "@", "--summary"]),
        "",
        "rollback must restore the branch tip tree exactly"
    );

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();
    assert_eq!(paths(&resolution.resolved), [LOCK, LOCK]);
    assert!(repo.conflicted_commits().is_empty());
}

const EXTRA: &str = "extra.txt";

/// The state a cut-off run left behind: commit X was pushed, the run kept
/// amending it, and its successor restaged the amendment onto X, so X and a
/// child of X carry one change id. `main` then moved, and rebasing onto it
/// left the lockfile conflicted.
fn inherited_divergence() -> (Rebased, String) {
    let root = tempfile::tempdir().unwrap();
    let repo = Rebased {
        workspace: JjRepo::new(root.path()).worker,
        _root: root,
    };
    let write = |path: &str, content: &str| std::fs::write(repo.workspace.join(path), content).unwrap();
    // Later jj drops an identical copy while rebasing unless asked not to;
    // jj 0.26, which produced this state, never does.
    let keep_divergent = repo.jj(&["rebase", "--help"]).contains("--keep-divergent");
    let rebase = |args: &[&str]| {
        let mut args = args.to_vec();
        if keep_divergent {
            args.push("--keep-divergent");
        }
        repo.jj(&args);
    };

    write(LOCK, "base\n");
    write(CODE, "base\n");
    repo.jj(&["commit", "-m", "seed"]);
    repo.jj(&["bookmark", "set", "main", "-r", "@-"]);
    write(LOCK, "branch\n");
    write(CODE, "pushed\n");
    repo.jj(&["describe", "-m", "feature"]);
    let pushed = repo.working_copy("commit_id");
    // An amendment the restage applies cleanly on top of the pushed commit.
    write(EXTRA, "amended\n");
    repo.jj(&["debug", "snapshot"]);
    repo.jj(&["bookmark", "set", "published", "-r", &pushed]);
    rebase(&["rebase", "-r", "@", "-d", &pushed]);
    let tip = repo.working_copy("commit_id");
    let change = repo.working_copy("change_id");

    repo.jj(&["new", "main", "-m", "upstream"]);
    write(LOCK, "upstream\n");
    repo.jj(&["bookmark", "set", "main", "-r", "@"]);
    repo.jj(&["edit", &tip]);
    rebase(&["rebase", "-b", "@", "-d", "main"]);
    let visible = repo.jj(&[
        "log",
        "-r",
        &format!("present({change})"),
        "--no-graph",
        "-T",
        "commit_id ++ \"\\n\"",
    ]);
    assert_eq!(visible.lines().count(), 2, "fixture must be divergent");
    assert_eq!(repo.conflicted_commits(), ["feature", "feature"]);
    (repo, change)
}

#[tokio::test]
async fn an_inherited_divergent_change_is_repaired_then_resolved() {
    let (repo, change) = inherited_divergence();

    let resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();

    let [repair] = resolution.repaired_divergence.as_slice() else {
        panic!("expected one repair, got {:?}", resolution.repaired_divergence);
    };
    assert_eq!(repair.change_id, change);
    let boss_jj_divergence::Action::Reidentified { new_change_id, .. } = &repair.action else {
        panic!("the copies differ, so both must be kept: {repair:?}");
    };
    assert_eq!(repo.working_copy("change_id"), *new_change_id);
    assert_eq!(repo.working_copy("divergent"), "false");
    assert_eq!(repo.working_copy("description.first_line()"), "feature");
    assert!(resolution.remaining.is_empty(), "{:?}", resolution.remaining);
    assert_eq!(paths(&resolution.resolved), [LOCK]);
    assert!(repo.conflicted_commits().is_empty());
    // Both patches survive: the pushed commit below, the amendment on top.
    assert_eq!(repo.read(CODE), "pushed\n");
    assert_eq!(repo.read(EXTRA), "amended\n");
    assert_eq!(repo.read(LOCK), "regenerated 0\n");
    assert_eq!(repo.jj(&["diff", "-r", "@", "--summary"]).trim(), format!("A {EXTRA}"));
}

#[tokio::test]
async fn with_the_kill_switch_off_a_divergent_change_is_refused_untouched() {
    let (repo, change) = inherited_divergence();
    let before = repo.working_copy("commit_id");

    let failure = resolve_rebase_conflicts(&repo.workspace, "main", &registry(Behaviour::Regenerate), false)
        .await
        .unwrap_err();

    assert!(failure.reason.contains("is divergent"), "{}", failure.reason);
    failure.rollback.unwrap();
    assert_eq!(repo.working_copy("commit_id"), before);
    assert_eq!(repo.working_copy("change_id"), change);
}

#[tokio::test]
async fn bookmark_cleanup_failure_keeps_successful_resolutions() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    let mut resolution = repo.resolve(Behaviour::Regenerate).await.unwrap();
    let mut jj = Jj::locate(&repo.workspace).await.unwrap();
    // Force cleanup to fail even on jj versions that accept deleting an absent bookmark.
    jj.workspace = repo.workspace.join("missing-workspace");
    resolution.cleanup_warning = cleanup_bookmark(&jj).await;
    let warning = resolution.cleanup_warning.as_ref().unwrap();
    assert!(warning.contains(&jj.tip));
    assert!(warning.contains("Resolutions were kept"));
    assert_eq!(paths(&resolution.resolved), [LOCK]);
    assert!(resolution.remaining.is_empty());
    assert!(repo.conflicted_commits().is_empty());
    assert_eq!(repo.read(LOCK), "regenerated 0\n");
    assert!(should_record(&resolution));
}

#[test]
fn a_repair_that_stopped_partway_is_not_reported_as_unchanged() {
    let failed = |in_progress| {
        describe_failure(&repair_failure(boss_jj_divergence::RepairFailure {
            completed: Vec::new(),
            in_progress,
            error: "jj abandon failed".to_owned(),
        }))
    };

    let partway = failed(Some(("a".repeat(32), "b".repeat(40))));
    assert!(partway.contains("the workspace WAS changed"), "{partway}");
    assert!(!partway.contains("No file was changed"), "{partway}");

    let untouched = failed(None);
    assert!(untouched.contains("No file was changed"), "{untouched}");
}

#[tokio::test]
async fn failed_rules_read_does_not_rewrite_divergence() {
    let (repo, change) = inherited_divergence();
    let before = repo.working_copy("commit_id");
    let (registry, repair, warning) = registry_or_fallback("main", Err("socket unavailable".into()));
    assert!(!repair);
    assert!(warning.unwrap().contains("automatic divergence repair disabled"));

    let failure = resolve_rebase_conflicts(&repo.workspace, "main", &registry, repair)
        .await
        .unwrap_err();

    assert!(failure.reason.contains("is divergent"), "{}", failure.reason);
    failure.rollback.unwrap();
    assert_eq!(repo.working_copy("commit_id"), before);
    assert_eq!(repo.working_copy("change_id"), change);
}

fn temporary_bookmarks(repo: &Rebased) -> Vec<String> {
    repo.jj(&[
        "bookmark",
        "list",
        "-T",
        "name ++ \"\\n\"",
        "glob:boss-resolve-rebase-*",
    ])
    .lines()
    .map(str::to_owned)
    .collect()
}

#[tokio::test]
async fn the_temporary_bookmark_is_gone_after_a_failed_resolution() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    repo.resolve(Behaviour::Delete).await.unwrap_err();
    assert!(temporary_bookmarks(&repo).is_empty());
}

#[tokio::test]
async fn the_temporary_bookmark_is_gone_after_an_abandoned_run() {
    let repo = Rebased::new(&[&[(LOCK, "branch\n")]], &[(LOCK, "upstream\n")]);
    let registry = registry(Behaviour::Hang);
    let mut run = Box::pin(resolve_rebase_conflicts(&repo.workspace, "main", &registry, true));
    // Drive the run until it holds the bookmark.
    while temporary_bookmarks(&repo).is_empty() {
        let step = tokio::time::timeout(std::time::Duration::from_millis(50), &mut run).await;
        assert!(step.is_err(), "the run must not finish");
    }
    drop(run);
    assert!(temporary_bookmarks(&repo).is_empty());
}

#[tokio::test]
async fn only_day_old_leftover_bookmarks_are_forgotten() {
    let repo = Rebased::new(&[&[(CODE, "branch\n")]], &[(LOCK, "upstream\n")]);
    let now = since_epoch().unwrap().as_nanos();
    let fresh = format!("boss-resolve-rebase-1-{now}");
    for name in ["boss-resolve-rebase-1-1000", &fresh] {
        repo.jj(&["bookmark", "set", name, "-r", "@"]);
    }
    forget_leftovers(&repo.workspace).await.unwrap();
    assert_eq!(temporary_bookmarks(&repo), [fresh]);
}

#[test]
fn leftover_pruning_requires_an_explicit_successful_permission() {
    let absent: boss_protocol::ConflictRulesView = serde_json::from_str(r#"{"recipes":[],"keep_both":[]}"#).unwrap();
    assert!(!pruning_allowed(&Ok(FrontendEvent::ConflictRulesResult {
        rules: absent,
        repair_divergence: true,
    })));
    assert!(!pruning_allowed(&Err("hub unavailable".into())));
    assert!(!pruning_allowed(&Ok(FrontendEvent::WorkError {
        message: "hub unavailable".into()
    })));
    for enabled in [true, false] {
        assert_eq!(
            pruning_allowed(&Ok(FrontendEvent::ConflictRulesResult {
                rules: boss_protocol::ConflictRulesView {
                    forget_leftover_bookmarks: enabled,
                    ..Default::default()
                },
                repair_divergence: true,
            })),
            enabled
        );
    }
}

#[tokio::test]
async fn cancelling_bookmark_creation_kills_the_child_before_it_can_mutate() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Rebased::new(&[&[(CODE, "branch\n")]], &[(LOCK, "upstream\n")]);
    let mut jj = Jj::locate(&repo.workspace).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("delayed-jj");
    let started = dir.path().join("started");
    let release = dir.path().join("release");
    let real = std::fs::canonicalize(&jj.binary).unwrap();
    let script_contents = format!(
        "#!/bin/sh\necho $$ > '{}.tmp'\nmv '{}.tmp' '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\nexec '{}' \"$@\"\n",
        started.display(),
        started.display(),
        started.display(),
        release.display(),
        real.display()
    );
    // Write through a child shell so this test process never holds a write fd
    // on the script; otherwise a sibling thread's fork can briefly inherit it
    // before execve and make Linux fail exec with ETXTBSY ("Text file busy").
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
        .arg(&script)
        .arg(&script_contents)
        .status()
        .expect("failed to write delayed-jj test script via /bin/sh");
    assert!(written.success(), "writing delayed-jj test script failed: {written}");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    jj.binary = script.into_os_string();
    let args = ["bookmark", "set", &jj.tip, "-r", "@"];
    let mut creation = Box::pin(jj.run(&args));
    while !started.exists() {
        if let Ok(result) = tokio::time::timeout(Duration::from_millis(10), &mut creation).await {
            panic!("delayed-jj exited before creating started marker: {result:?}");
        }
    }
    let pid = std::fs::read_to_string(&started).unwrap();
    drop(creation);
    // The child cannot reach jj until released. Wait for this specific child
    // to disappear, rather than racing a fixed delay against its mutation.
    let stopped = tokio::time::timeout(Duration::from_secs(5), async {
        while std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // Release a surviving child even if the assertion fails.
    std::fs::write(&release, "go").unwrap();
    assert!(stopped.is_ok(), "cancelled bookmark creator was left running");
    assert!(temporary_bookmarks(&repo).is_empty());
}
