//! Restaging preserved work whose changes were partly pushed before the run
//! was cut off.

use super::*;

/// Point `published` at `revision` and fetch it into the shared store.
fn publish(repo: &JjRepo, revision: &str) -> String {
    JjRepo::run(&repo.worker, &["bookmark", "set", "published", "-r", revision]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    commit_at(&repo.worker, "published@origin")
}

fn at(repo: &JjRepo, revision: &str, template: &str) -> String {
    JjRepo::run(
        &repo.replacement,
        &["log", "--no-graph", "-r", revision, "-T", template],
    )
}

fn at_worker(repo: &JjRepo, revision: &str, template: &str) -> String {
    JjRepo::run(
        &repo.worker,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            revision,
            "-T",
            template,
        ],
    )
}

fn summary(repo: &JjRepo, revision: &str) -> String {
    JjRepo::run(&repo.replacement, &["diff", "-r", revision, "--summary"])
        .trim()
        .to_owned()
}

fn read(repo: &JjRepo, file: &str) -> String {
    std::fs::read_to_string(repo.replacement.join(file)).unwrap()
}

/// A run pushed `work`, then changed that commit with `amend` and was cut off.
/// Returns the record, the preserved tip and the pushed commit.
async fn pushed_then_amended(repo: &JjRepo, amend: impl FnOnce(&JjRepo)) -> (ExecutionBookmark, PreservedTip, String) {
    let record = create(&LocalJj, &repo.worker, "exec_split", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "pushed").unwrap();
    JjRepo::run(&repo.worker, &["describe", "-m", "Pushed work"]);
    let pushed = publish(repo, "@");
    JjRepo::run(&repo.worker, &["--ignore-immutable", "edit", &pushed]);
    amend(repo);
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    (record, saved, pushed)
}

fn rewrite_work(repo: &JjRepo) {
    std::fs::write(repo.worker.join("work"), "pushed then amended").unwrap();
    JjRepo::run(&repo.worker, &["--ignore-immutable", "debug", "snapshot"]);
}

fn reword(repo: &JjRepo) {
    JjRepo::run(&repo.worker, &["--ignore-immutable", "describe", "-m", "Reworded work"]);
}

async fn restore_on(repo: &JjRepo, record: &ExecutionBookmark, saved: &PreservedTip, position: &str) -> RestoreReport {
    JjRepo::run(&repo.replacement, &["new", position]);
    restore_preserved(&LocalJj, record, &repo.replacement, Some(saved))
        .await
        .unwrap()
        .unwrap()
}

/// The pushed copy is on a branch the destination does not contain, so
/// restaging must bring the whole patch, even for a reworded copy whose tree
/// matches the pushed one.
async fn pushed_twin_outside_the_destination(amend: fn(&JjRepo), expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let (record, saved, pushed) = pushed_then_amended(&repo, amend).await;
    // Something else was built on the pushed commit, so it is still visible
    // beside the amendment although the destination does not contain it.
    JjRepo::run(&repo.replacement, &["new", &pushed, "-m", "Built on the push"]);
    assert_eq!(visible_commits_of(&repo, &saved.change_id).len(), 2);

    let report = restore_on(&repo, &record, &saved, "main").await;

    assert_eq!(read(&repo, "work"), expected);
    assert_eq!(summary(&repo, "@"), "A work");
    assert_eq!(at(&repo, "@", "conflict"), "false");
    assert_eq!(at(&repo, "@", "divergent"), "false");
    assert_ne!(at(&repo, "@", "change_id"), saved.change_id);
    assert!(
        report.divergence_repairs.contains("kept both"),
        "{}",
        report.divergence_repairs
    );
}

#[tokio::test]
async fn an_amendment_of_a_commit_pushed_elsewhere_keeps_its_whole_patch() {
    pushed_twin_outside_the_destination(rewrite_work, "pushed then amended").await;
}

#[tokio::test]
async fn a_rewording_of_a_commit_pushed_elsewhere_keeps_its_whole_patch() {
    pushed_twin_outside_the_destination(reword, "pushed").await;
}

#[tokio::test]
async fn a_dropped_rewording_is_named_in_the_repair_record() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let (record, saved, pushed) = pushed_then_amended(&repo, reword).await;

    let report = restore_on(&repo, &record, &saved, &pushed).await;

    assert!(
        report
            .divergence_repairs
            .contains("its description differed and was discarded: \"Reworded work\""),
        "{}",
        report.divergence_repairs
    );
}

#[tokio::test]
async fn a_pushed_commit_amended_to_empty_below_new_work_does_not_diverge() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let (record, saved, pushed) = pushed_then_amended(&repo, |repo| {
        std::fs::remove_file(repo.worker.join("work")).unwrap();
        JjRepo::run(&repo.worker, &["--ignore-immutable", "debug", "snapshot"]);
        JjRepo::run(&repo.worker, &["new", "-m", "Child work"]);
        std::fs::write(repo.worker.join("child"), "child").unwrap();
    })
    .await;
    let amended_change = at_worker(&repo, "@-", "change_id");

    restore_on(&repo, &record, &saved, &pushed).await;

    assert_eq!(visible_commits_of(&repo, &amended_change).len(), 1);
    assert!(!repo.replacement.join("work").exists());
    assert_eq!(read(&repo, "child"), "child");
    assert_eq!(at(&repo, "@", "conflict"), "false");
}

/// A run pushed a two-commit stack, amended the lower commit (and with
/// `amend_upper` the upper one too) and was cut off; restore it onto the
/// pushed head. Returns the report, the pushed head and both change ids.
async fn restore_amended_stack(repo: &JjRepo, amend_upper: bool) -> (RestoreReport, String, [String; 2]) {
    let record = create(&LocalJj, &repo.worker, "exec_stack", "local").await.unwrap();
    std::fs::write(repo.worker.join("lower"), "lower").unwrap();
    JjRepo::run(&repo.worker, &["describe", "-m", "Lower"]);
    let lower = at_worker(repo, "@", "change_id");
    JjRepo::run(&repo.worker, &["new", "-m", "Upper"]);
    std::fs::write(repo.worker.join("upper"), "upper").unwrap();
    JjRepo::snapshot(&repo.worker);
    let upper = at_worker(repo, "@", "change_id");
    let pushed = publish(repo, "@");
    let pushed_lower = at_worker(repo, &format!("{pushed}-"), "commit_id");
    JjRepo::run(&repo.worker, &["--ignore-immutable", "edit", &pushed_lower]);
    std::fs::write(repo.worker.join("lower"), "lower amended").unwrap();
    JjRepo::run(&repo.worker, &["--ignore-immutable", "debug", "snapshot"]);
    JjRepo::run(&repo.worker, &["edit", "children(@)"]);
    if amend_upper {
        std::fs::write(repo.worker.join("upper"), "upper amended").unwrap();
        JjRepo::snapshot(&repo.worker);
    }
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    let report = restore_on(repo, &record, &saved, &pushed).await;
    (report, pushed, [lower, upper])
}

#[tokio::test]
async fn amending_below_a_pushed_stack_leaves_only_the_amendment() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());

    let (report, pushed, changes) = restore_amended_stack(&repo, false).await;

    assert_eq!(at(&repo, "@-", "commit_id"), pushed, "{}", report.divergence_repairs);
    assert_eq!(summary(&repo, "@"), "M lower");
    assert_eq!(read(&repo, "lower"), "lower amended");
    assert_eq!(read(&repo, "upper"), "upper");
    assert!(report.conflicts.is_empty(), "{}", report.conflicts);
    for change in changes {
        assert_eq!(visible_commits_of(&repo, &change).len(), 1);
    }
}

#[tokio::test]
async fn amending_both_commits_of_a_pushed_stack_restages_each_amendment() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());

    let (report, pushed, changes) = restore_amended_stack(&repo, true).await;

    assert_eq!(at(&repo, "@--", "commit_id"), pushed, "{}", report.divergence_repairs);
    assert_eq!(summary(&repo, "@-"), "M lower");
    assert_eq!(summary(&repo, "@"), "M upper");
    assert_eq!(read(&repo, "lower"), "lower amended");
    assert_eq!(read(&repo, "upper"), "upper amended");
    assert!(report.conflicts.is_empty(), "{}", report.conflicts);
    for change in changes {
        assert_eq!(visible_commits_of(&repo, &change).len(), 1);
    }
}

#[tokio::test]
async fn with_the_kill_switch_off_the_amendment_is_restaged_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let (record, saved, pushed) = pushed_then_amended(&repo, rewrite_work).await;
    JjRepo::run(&repo.replacement, &["new", &pushed]);

    let report = restore_preserved_with(&LocalJj, &record, &repo.replacement, Some(&saved), false)
        .await
        .unwrap()
        .unwrap();

    assert!(report.divergence_repairs.is_empty(), "{}", report.divergence_repairs);
    assert_eq!(at(&repo, "@", "change_id"), saved.change_id);
    assert_eq!(visible_commits_of(&repo, &saved.change_id).len(), 2);
}

/// Real jj that loses `restore`, which the split reaches after it has already
/// created a commit.
struct FailsMidSplit;

#[async_trait]
impl Jj for FailsMidSplit {
    async fn shared_repo(&self, workspace: &Path) -> Result<PathBuf> {
        LocalJj.shared_repo(workspace).await
    }
    async fn run(&self, workspace: &Path, args: &[&str]) -> Result<String> {
        if args.first() == Some(&"restore") {
            anyhow::bail!("restore refused");
        }
        LocalJj.run(workspace, args).await
    }
}

#[tokio::test]
async fn a_split_that_fails_partway_is_not_retried_as_a_transport_failure() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let (record, saved, pushed) = pushed_then_amended(&repo, rewrite_work).await;
    JjRepo::run(&repo.replacement, &["new", &pushed]);

    let err = restore_preserved(&FailsMidSplit, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap_err();

    assert!(err.to_string().contains("restore refused"), "{err:#}");
    assert!(is_pointer_integrity_error(&err), "{err:#}");
}
