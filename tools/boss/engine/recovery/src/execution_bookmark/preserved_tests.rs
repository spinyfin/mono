use super::*;
use boss_engine_test_git::jj::JjRepo;

/// A store whose `main` is published: fetched from its own `origin`, so
/// `main@origin` exists and `::remote_bookmarks()` covers the baseline.
pub(super) fn fixture(root: &Path) -> JjRepo {
    let repo = JjRepo::with_origin(root);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    repo
}

fn names(repo: &JjRepo) -> String {
    JjRepo::run(&repo.repo, &["bookmark", "list", "-T", "name ++ \"\\n\""])
}

/// The boundary commit was hidden by `action` after the lease boundary; a
/// read at that boundary must not bookmark it or make it visible again.
async fn lease_boundary_read_never_resurrects_hidden_work(action: &str, ownership: BoundaryOwnership) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_hidden_history", "local")
        .await
        .unwrap();
    if action == "squash" {
        std::fs::write(repo.worker.join("parent"), "parent work").unwrap();
        JjRepo::run(&repo.worker, &["new", "-m", "Child work"]);
    }
    std::fs::write(repo.worker.join("work"), "work to rewrite or abandon").unwrap();
    let hidden = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    let boundary = now_millis().await;
    match action {
        "commit" => {
            JjRepo::run(&repo.worker, &["commit", "-m", "Published work"]);
        }
        "squash" => {
            JjRepo::run(&repo.worker, &["squash", "-m", "Published combined work"]);
        }
        _ => {
            JjRepo::run(&repo.worker, &["abandon", "@"]);
        }
    }
    if action != "abandon" {
        JjRepo::run(&repo.worker, &["bookmark", "set", "published", "-r", "@-"]);
        JjRepo::run(&repo.worker, &["git", "export"]);
        JjRepo::run(&repo.repo, &["git", "fetch"]);
    }
    let source = WorkspaceTipSource::LeaseBoundary {
        unix_millis: boundary,
        ownership,
    };
    assert!(
        !super::preserved::commit_is_visible(&LocalJj, &repo.repo, hidden.trim())
            .await
            .unwrap()
    );
    let outcome = preserve_from(&LocalJj, &record, &repo.worker, None, None, source)
        .await
        .unwrap();
    assert!(outcome.tip.is_none(), "{action}: {outcome:?}");
    assert!(outcome.inspect.is_none(), "{action}: {outcome:?}");
    assert!(!names(&repo).contains("preserved/exec_hidden_history"));
    assert!(
        !super::preserved::commit_is_visible(&LocalJj, &repo.repo, hidden.trim())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn lease_boundary_read_never_resurrects_committed_work_of_a_free_workspace() {
    lease_boundary_read_never_resurrects_hidden_work("commit", BoundaryOwnership::FreeUnproven).await;
}

#[tokio::test]
async fn lease_boundary_read_never_resurrects_committed_work_of_a_reassigned_workspace() {
    lease_boundary_read_never_resurrects_hidden_work("commit", BoundaryOwnership::Reassigned).await;
}

#[tokio::test]
async fn lease_boundary_read_never_resurrects_squashed_work_of_a_free_workspace() {
    lease_boundary_read_never_resurrects_hidden_work("squash", BoundaryOwnership::FreeUnproven).await;
}

#[tokio::test]
async fn lease_boundary_read_never_resurrects_squashed_work_of_a_reassigned_workspace() {
    lease_boundary_read_never_resurrects_hidden_work("squash", BoundaryOwnership::Reassigned).await;
}

#[tokio::test]
async fn lease_boundary_read_never_resurrects_abandoned_work_of_a_free_workspace() {
    lease_boundary_read_never_resurrects_hidden_work("abandon", BoundaryOwnership::FreeUnproven).await;
}

#[tokio::test]
async fn lease_boundary_read_never_resurrects_abandoned_work_of_a_reassigned_workspace() {
    lease_boundary_read_never_resurrects_hidden_work("abandon", BoundaryOwnership::Reassigned).await;
}

async fn preserve_tip(jj: &LocalJj, record: &ExecutionBookmark, workspace: &Path) -> Result<Option<PreservedTip>> {
    Ok(preserve(jj, record, workspace, None, None).await?.tip)
}

/// Three concurrent rewrites leave the preserved bookmark conflicted. With
/// `on_pr` variants already in the PR history, restoration prefers one of
/// them; with none, the newest variant in jj's evolution is restaged.
async fn conflicted_variants_prefer_pr_ancestry_then_jj_evolution(on_pr: usize) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_divergent", "local").await.unwrap();
    std::fs::write(repo.worker.join("common"), "common unpublished parent").unwrap();
    JjRepo::run(&repo.worker, &["new", "-m", "Diverging child"]);
    std::fs::write(repo.worker.join("work"), "preserved work").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    let op = JjRepo::run(&repo.repo, &["op", "log", "--no-graph", "-n", "1", "-T", "id"]);
    for title in ["Earlier variant", "Middle variant", "Later variant"] {
        JjRepo::run(&repo.repo, &["--at-op", &op, "describe", &saved.commit_id, "-m", title]);
    }
    let variants = JjRepo::run(
        &repo.repo,
        &[
            "log",
            "--no-graph",
            "-r",
            &revision(&preserved_name(&record.execution_id)),
            "-T",
            "commit_id ++ \"\\n\"",
        ],
    );
    assert_eq!(variants.lines().count(), 3);
    let mut positioning = vec!["new", "-m", "Current PR head"];
    if on_pr == 0 {
        positioning.push("main");
    } else {
        positioning.push("description(substring:\"Earlier variant\")");
        if on_pr == 2 {
            positioning.push("description(substring:\"Middle variant\")");
        }
    }
    JjRepo::run(&repo.replacement, &positioning);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    if on_pr > 0 {
        assert!(
            report.commits.is_empty(),
            "PR history already contains the selected variant"
        );
    } else {
        assert!(report.commits.contains("Later variant"), "{}", report.commits);
    }
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("work")).unwrap(),
        "preserved work"
    );
}

#[tokio::test]
async fn conflicted_variants_off_the_pr_restage_the_newest_evolution() {
    conflicted_variants_prefer_pr_ancestry_then_jj_evolution(0).await;
}

#[tokio::test]
async fn conflicted_variants_prefer_the_one_variant_in_pr_ancestry() {
    conflicted_variants_prefer_pr_ancestry_then_jj_evolution(1).await;
}

#[tokio::test]
async fn conflicted_variants_prefer_pr_ancestry_holding_two_variants() {
    conflicted_variants_prefer_pr_ancestry_then_jj_evolution(2).await;
}

#[tokio::test]
async fn unpushed_tip_creates_exactly_one_bookmark_and_release_retry_reuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_preserve", "local").await.unwrap();
    let before = names(&repo);
    std::fs::write(repo.worker.join("work"), "uncommitted edits").unwrap();
    let tip = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    assert_eq!(tip.count, 1);
    assert_eq!(names(&repo).lines().count(), before.lines().count() + 1);
    assert!(names(&repo).contains("preserved/exec_preserve"));
    assert_eq!(
        JjRepo::run(&repo.worker, &["log", "-r", "@", "--no-graph", "-T", "change_id"]),
        tip.change_id
    );
    assert_eq!(preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap(), Some(tip));
    assert_eq!(names(&repo).lines().count(), before.lines().count() + 1);
}

#[tokio::test]
async fn later_unpublished_work_moves_the_preserved_bookmark() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_move", "local").await.unwrap();
    std::fs::write(repo.worker.join("first"), "first unpublished").unwrap();
    let first = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.worker, &["new", "-m", "Later unpublished work"]);
    std::fs::write(repo.worker.join("second"), "second unpublished").unwrap();
    let second = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    assert_ne!(second.commit_id, first.commit_id);
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &[
                "log",
                "--no-graph",
                "-r",
                &revision(&preserved_name(&record.execution_id)),
                "-T",
                "commit_id",
            ],
        ),
        second.commit_id
    );
    assert!(
        std::fs::read_to_string(repo.worker.join("second"))
            .unwrap()
            .contains("second")
    );
}

#[tokio::test]
async fn recycled_workspace_cannot_replace_unadopted_preserved_work() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_recycled", "local").await.unwrap();
    std::fs::write(repo.worker.join("first"), "original unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.replacement, &["new", "main"]);
    std::fs::write(repo.replacement.join("other"), "another occupant").unwrap();
    let outcome = preserve(&LocalJj, &record, &repo.replacement, None, None)
        .await
        .unwrap();
    let inspect = outcome.inspect.as_ref().expect("teardown must inspect, not refuse");
    let live = inspect
        .workspace_commit_id
        .clone()
        .expect("live workspace tip is reported");
    let archive = preserved_archive_name(&record.execution_id, &live);
    assert!(
        names(&repo).contains(&archive),
        "single unrelated tip archives the live tip"
    );
    assert!(
        inspect
            .reason
            .contains(&format!("live workspace retained at {archive}"))
    );
    assert_eq!(
        outcome.tip.as_ref().map(|tip| tip.commit_id.as_str()),
        Some(saved.commit_id.as_str())
    );
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &[
                "log",
                "--no-graph",
                "-r",
                &preserved_name(&record.execution_id),
                "-T",
                "commit_id"
            ]
        ),
        saved.commit_id
    );
}

#[tokio::test]
async fn published_work_and_empty_trailing_commit_create_no_bookmark() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_published", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "published edits").unwrap();
    JjRepo::run(&repo.worker, &["bookmark", "set", "published", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    JjRepo::run(&repo.worker, &["new", "-m", "Empty trailing commit"]);
    let before = names(&repo);
    assert_eq!(preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap(), None);
    assert_eq!(names(&repo), before);
}

/// The real store, counting the operation views a journal walk loads: each
/// `--at-op` read is one `jj` process against one historical view.
struct ViewLoads(std::sync::atomic::AtomicUsize);

#[async_trait]
impl Jj for ViewLoads {
    async fn run(&self, repo: &Path, args: &[&str]) -> Result<String> {
        if args.contains(&"--at-op") {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        LocalJj.run(repo, args).await
    }

    async fn shared_repo(&self, workspace: &Path) -> Result<PathBuf> {
        LocalJj.shared_repo(workspace).await
    }
}

#[tokio::test]
async fn missing_and_forgotten_workspace_uses_last_journaled_working_copy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_lost", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "journaled edits").unwrap();
    let tip = JjRepo::run(&repo.worker, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    std::fs::remove_dir_all(&repo.worker).unwrap();
    JjRepo::run(&repo.repo, &["workspace", "forget", "worker"]);
    // Unrelated operations bury the forget in the journal. The forget lookup
    // reads only journal metadata and then loads the one view just before the
    // forget, so its cost does not grow with the journal and it can never run
    // into `OP_VIEW_LOAD_LIMIT` the way a per-operation walk would.
    for i in 0..3 {
        JjRepo::run(
            &repo.repo,
            &[
                "--ignore-working-copy",
                "describe",
                "-m",
                &format!("Unrelated operation {i}"),
            ],
        );
    }
    let jj = ViewLoads(Default::default());
    let saved = preserve(&jj, &record, &repo.worker, None, None)
        .await
        .unwrap()
        .tip
        .unwrap();
    assert_eq!(saved.commit_id, tip);
    assert_eq!(saved.count, 1);
    assert_eq!(
        jj.0.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the forget lookup must load the pre-forget view only, never walk the journal"
    );
}

/// Cube positions a successor on an empty child of `main`, described or not.
/// Restaging must not keep that positioning commit as an ancestor.
async fn production_positioning_commits_are_not_restage_ancestors(description: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_position", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    let mut args = vec!["new", "main"];
    if let Some(description) = description {
        args.extend(["-m", description]);
    }
    JjRepo::run(&repo.replacement, &args);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        report.base_sha,
        JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", "main", "-T", "commit_id"])
    );
    assert!(
        JjRepo::run(
            &repo.replacement,
            &["log", "--no-graph", "-r", "(::@ ~ ::main) & empty()", "-T", "commit_id"]
        )
        .is_empty()
    );
}

#[tokio::test]
async fn undescribed_positioning_commit_is_not_a_restage_ancestor() {
    production_positioning_commits_are_not_restage_ancestors(None).await;
}

#[tokio::test]
async fn described_positioning_commit_is_not_a_restage_ancestor() {
    production_positioning_commits_are_not_restage_ancestors(Some("Fresh execution")).await;
}

struct FailedRecordedLookup;

#[async_trait]
impl Jj for FailedRecordedLookup {
    async fn shared_repo(&self, _: &Path) -> Result<PathBuf> {
        Ok(PathBuf::from("store"))
    }
    async fn run(&self, _: &Path, args: &[&str]) -> Result<String> {
        if args.iter().any(|arg| arg.starts_with("present(")) {
            anyhow::bail!("SSH transport unavailable");
        }
        Ok(String::new())
    }
}

#[tokio::test]
async fn recorded_commit_transport_failure_is_not_an_integrity_verdict() {
    let record = ExecutionBookmark {
        execution_id: "exec_transport".into(),
        repo_path: "store".into(),
        host_id: "remote".into(),
        base_commit: None,
        pr_head_before: None,
    };
    let saved = PreservedTip {
        change_id: "change".into(),
        commit_id: "commit".into(),
        count: 1,
    };
    let err = restore_preserved(&FailedRecordedLookup, &record, Path::new("workspace"), Some(&saved))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("SSH transport unavailable"));
    assert!(!is_pointer_integrity_error(&err));
}

#[tokio::test]
async fn restoration_follows_rewrites_and_keeps_change_ids_on_new_base() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_restore", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "preserved edits").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.worker, &["describe", "-m", "Rewritten description"]);
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "New upstream"]);
    std::fs::write(repo.replacement.join("upstream"), "upstream edits").unwrap();
    let base = JjRepo::run(&repo.replacement, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.base_sha, base);
    assert!(report.conflicts.is_empty());
    let empty = JjRepo::run(
        &repo.replacement,
        &[
            "log",
            "--no-graph",
            "-r",
            &format!("({base}..@) & empty()"),
            "-T",
            "commit_id ++ \"\\n\"",
        ],
    );
    assert!(
        empty.trim().is_empty(),
        "restaging must not insert empty commits: {empty}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("work")).unwrap(),
        "preserved edits"
    );
    assert!(repo.replacement.join("upstream").exists());
    assert_eq!(
        JjRepo::run(&repo.replacement, &["log", "-r", "@", "--no-graph", "-T", "change_id"]),
        saved.change_id
    );
    create_from(
        &LocalJj,
        &repo.replacement,
        "exec_next",
        "local",
        None,
        report.inherited_base.as_deref(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn restoration_keeps_content_conflicts_for_worker_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_conflicts", "local").await.unwrap();
    std::fs::write(repo.worker.join("base.txt"), "worker edits\n").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "Upstream edits"]);
    std::fs::write(repo.replacement.join("base.txt"), "upstream edits\n").unwrap();
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    assert!(!report.conflicts.is_empty());
    assert!(report.instructions().contains("FIRST TASK"));
    let file = std::fs::read_to_string(repo.replacement.join("base.txt")).unwrap();
    assert!(file.contains("worker edits") && file.contains("upstream edits"));
}

#[tokio::test]
async fn missing_bookmark_falls_back_to_the_recorded_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_hidden", "local").await.unwrap();
    std::fs::write(repo.worker.join("hidden"), "recorded unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(
        &repo.repo,
        &["bookmark", "delete", &preserved_name(&record.execution_id)],
    );
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "Current PR head"]);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    assert!(report.commits.contains("recorded unpublished") || !report.commits.is_empty());
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("hidden")).unwrap(),
        "recorded unpublished"
    );
}

#[tokio::test]
async fn missing_bookmark_and_missing_commit_are_an_integrity_failure() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_gone", "local").await.unwrap();
    std::fs::write(repo.worker.join("gone"), "unpublished").unwrap();
    preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap();
    JjRepo::run(
        &repo.repo,
        &["bookmark", "delete", &preserved_name(&record.execution_id)],
    );
    let recorded = PreservedTip {
        // Not jj's root change id (32 `z`s), which `present()` would resolve.
        change_id: "kqkqkqkqkqkqkqkqkqkqkqkqkqkqkqkq".into(),
        // A well-formed id that is not the null revision and is not in this store.
        commit_id: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".into(),
        count: 1,
    };
    let err = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&recorded))
        .await
        .unwrap_err();
    assert!(is_pointer_integrity_error(&err), "{err:#}");
}

#[tokio::test]
async fn conflicted_preservation_requires_current_work_to_be_retained() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_variant", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "saved work").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    let op = JjRepo::run(&repo.repo, &["op", "log", "--no-graph", "-n", "1", "-T", "id"]);
    for title in ["First variant", "Second variant"] {
        JjRepo::run(&repo.repo, &["--at-op", &op, "describe", &saved.commit_id, "-m", title]);
    }
    // A conflicted bookmark: every target, on any jj.
    let name = revision(&preserved_name(&record.execution_id));
    let variants = JjRepo::run(
        &repo.repo,
        &["log", "--no-graph", "-r", &name, "-T", "commit_id ++ \"\\n\""],
    );
    assert_eq!(variants.lines().count(), 2);
    JjRepo::run(&repo.replacement, &["edit", variants.lines().next().unwrap()]);
    assert!(preserve_tip(&LocalJj, &record, &repo.replacement).await.is_ok());
    JjRepo::run(&repo.replacement, &["new", "-m", "Additional work"]);
    std::fs::write(repo.replacement.join("extra"), "not yet retained").unwrap();
    let outcome = preserve(&LocalJj, &record, &repo.replacement, None, None)
        .await
        .unwrap();
    let inspect = outcome.inspect.as_ref().expect("teardown must inspect, not refuse");
    let live = inspect
        .workspace_commit_id
        .clone()
        .expect("live workspace tip is reported");
    let archive = preserved_archive_name(&record.execution_id, &live);
    assert!(
        names(&repo).contains(&archive),
        "multiple unrelated tips archive the live tip"
    );
    assert!(
        inspect
            .reason
            .contains(&format!("live workspace retained at {archive}"))
    );
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &["log", "--no-graph", "-r", &name, "-T", "commit_id ++ \"\\n\""]
        ),
        variants
    );
}

#[tokio::test]
async fn reused_workspace_name_preserves_the_current_incarnation() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_reuse", "local").await.unwrap();
    std::fs::write(repo.worker.join("stale"), "previous occupant").unwrap();
    let stale = JjRepo::run(&repo.worker, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    std::fs::remove_dir_all(&repo.worker).unwrap();
    JjRepo::run(&repo.repo, &["workspace", "forget", "worker"]);
    JjRepo::run(
        &repo.repo,
        &[
            "workspace",
            "add",
            repo.worker.to_str().unwrap(),
            "--name",
            "worker",
            "-r",
            "main",
        ],
    );
    std::fs::write(repo.worker.join("fresh"), "new incarnation").unwrap();
    let fresh = JjRepo::run(&repo.worker, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(fresh, stale);
    std::fs::remove_dir_all(&repo.worker).unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    assert_eq!(saved.commit_id, fresh);
}

#[tokio::test]
async fn forget_lookup_matches_the_workspace_name_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let extra = dir.path().join("worker-extra");
    JjRepo::run(
        &repo.repo,
        &[
            "workspace",
            "add",
            extra.to_str().unwrap(),
            "--name",
            "worker-extra",
            "-r",
            "main",
        ],
    );
    std::fs::write(extra.join("stale"), "other workspace").unwrap();
    let stale = JjRepo::run(&extra, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    std::fs::remove_dir_all(&extra).unwrap();
    JjRepo::run(&repo.repo, &["workspace", "forget", "worker-extra"]);
    let record = create(&LocalJj, &repo.worker, "exec_exact", "local").await.unwrap();
    std::fs::write(repo.worker.join("current"), "this workspace").unwrap();
    let current = JjRepo::run(&repo.worker, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(current, stale);
    std::fs::remove_dir_all(&repo.worker).unwrap();
    JjRepo::run(&repo.repo, &["workspace", "forget", "worker"]);
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    assert_eq!(saved.commit_id, current);
}

#[tokio::test]
async fn restoring_a_conflicted_bookmark_resolves_it_so_later_work_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_resolve", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "saved work").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    let op = JjRepo::run(&repo.repo, &["op", "log", "--no-graph", "-n", "1", "-T", "id"]);
    for title in ["First variant", "Second variant"] {
        JjRepo::run(&repo.repo, &["--at-op", &op, "describe", &saved.commit_id, "-m", title]);
    }
    let name = revision(&preserved_name(&record.execution_id));
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &["log", "--no-graph", "-r", &name, "-T", "commit_id ++ \"\\n\""]
        )
        .lines()
        .count(),
        2
    );
    JjRepo::run(&repo.replacement, &["new", "main"]);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !report.discarded_tips.trim().is_empty(),
        "unselected variants must be named: {}",
        report.discarded_tips
    );
    assert!(
        !report.unrestaged_unpublished.trim().is_empty(),
        "unselected unpublished variants must keep a named archive: {}",
        report.unrestaged_unpublished
    );
    assert!(
        report.unrestaged_unpublished.contains("preserved-archive/"),
        "{}",
        report.unrestaged_unpublished
    );
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &["log", "--no-graph", "-r", &name, "-T", "commit_id ++ \"\\n\""]
        )
        .lines()
        .count(),
        1
    );
    JjRepo::run(&repo.replacement, &["new", "-m", "Additional work"]);
    std::fs::write(repo.replacement.join("extra"), "later unpublished").unwrap();
    let updated = preserve_tip(&LocalJj, &record, &repo.replacement)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", &name, "-T", "commit_id"]),
        updated.commit_id
    );
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("extra")).unwrap(),
        "later unpublished"
    );
}

#[tokio::test]
async fn missing_bookmark_keeps_recorded_unpublished_work() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_recorded", "local").await.unwrap();
    std::fs::write(repo.worker.join("kept"), "recorded unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(
        &repo.repo,
        &["bookmark", "delete", &preserved_name(&record.execution_id)],
    );
    JjRepo::run(&repo.replacement, &["new", "main"]);
    let kept = preserve(&LocalJj, &record, &repo.replacement, Some(&saved), None)
        .await
        .unwrap()
        .tip
        .unwrap();
    assert_eq!(kept.commit_id, saved.commit_id);
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &[
                "log",
                "--no-graph",
                "-r",
                &preserved_name(&record.execution_id),
                "-T",
                "commit_id"
            ]
        ),
        saved.commit_id
    );
}

#[tokio::test]
async fn missing_bookmark_recorded_inspect_failure_is_not_empty_work() {
    let record = ExecutionBookmark {
        execution_id: "exec_inspect".into(),
        repo_path: "store".into(),
        host_id: "remote".into(),
        base_commit: None,
        pr_head_before: None,
    };
    let saved = PreservedTip {
        change_id: "change".into(),
        commit_id: "commit".into(),
        count: 1,
    };
    let err = preserve(
        &FailedRecordedLookup,
        &record,
        Path::new("workspace"),
        Some(&saved),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("SSH transport unavailable"));
    assert!(!is_pointer_integrity_error(&err));
}

#[tokio::test]
async fn self_retry_amend_and_push_clears_preservation_without_resurrecting_hidden_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_retry", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "Current PR head"]);
    restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    std::fs::write(repo.replacement.join("work"), "amended and published").unwrap();
    JjRepo::snapshot(&repo.replacement);
    let change = JjRepo::run(&repo.replacement, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    assert_eq!(change, saved.change_id);
    let rewritten = JjRepo::run(&repo.replacement, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(rewritten, saved.commit_id);
    JjRepo::run(&repo.replacement, &["bookmark", "set", "published", "-r", "@"]);
    JjRepo::run(&repo.replacement, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    JjRepo::run(&repo.replacement, &["new", "-m", "Empty trailing commit"]);
    let outcome = preserve(&LocalJj, &record, &repo.replacement, Some(&saved), None)
        .await
        .unwrap();
    assert!(outcome.tip.is_none(), "published rewritten work must clear the row");
    assert!(outcome.inspect.is_none());
    let listed = names(&repo);
    assert!(
        !listed.lines().any(|name| name == "preserved/exec_retry"),
        "local preserved bookmark must be deleted: {listed}"
    );
    let visible = JjRepo::run(
        &repo.repo,
        &[
            "log",
            "--no-graph",
            "-r",
            &format!("present({})", saved.change_id),
            "-T",
            "commit_id ++ \"\\n\"",
        ],
    );
    assert_eq!(
        visible.lines().count(),
        1,
        "the change must not be divergent: {visible}"
    );
    assert!(!visible.lines().any(|id| id == saved.commit_id));
}

#[tokio::test]
async fn missing_bookmark_and_absent_recorded_preserves_fresh_unpublished_tip() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_absent", "local").await.unwrap();
    let recorded = PreservedTip {
        change_id: "kqkqkqkqkqkqkqkqkqkqkqkqkqkqkqkq".into(),
        commit_id: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".into(),
        count: 1,
    };
    std::fs::write(repo.worker.join("fresh"), "new unpublished").unwrap();
    let outcome = preserve(&LocalJj, &record, &repo.worker, Some(&recorded), None)
        .await
        .unwrap();
    let tip = outcome.tip.expect("fresh unpublished work must be recorded");
    assert_eq!(tip.count, 1);
    assert!(names(&repo).contains("preserved/exec_absent"));
    let inspect = outcome.inspect.expect("absent recorded tip must raise inspect");
    assert_eq!(inspect.existing_commit_id.as_deref(), Some(recorded.commit_id.as_str()));
    assert_eq!(inspect.workspace_commit_id.as_deref(), Some(tip.commit_id.as_str()));
    assert_eq!(inspect.workspace_count, Some(1));
    assert!(
        !names(&repo).contains("preserved-archive/exec_absent"),
        "preserved/<exec> already points at the live commit; no redundant archive"
    );
}

#[tokio::test]
async fn abandoned_restaged_tip_is_consumed_and_not_restaged() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_abandon", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "Current PR head"]);
    restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    JjRepo::run(&repo.replacement, &["abandon", "@"]);
    let outcome = preserve(&LocalJj, &record, &repo.replacement, Some(&saved), None)
        .await
        .unwrap();
    assert!(outcome.tip.is_none(), "abandoned work must clear the recorded tip");
    assert!(outcome.inspect.is_none());
    assert!(
        restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!repo.replacement.join("work").exists());
}

#[tokio::test]
async fn hidden_recorded_tip_does_not_replace_fresh_unpublished_work() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_hidden_fresh", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("work"), "unpublished").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "Current PR head"]);
    restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    JjRepo::run(&repo.replacement, &["abandon", "@"]);
    JjRepo::run(&repo.replacement, &["new", "-m", "Fresh unpublished tip"]);
    std::fs::write(repo.replacement.join("fresh"), "new unpublished").unwrap();
    let outcome = preserve(&LocalJj, &record, &repo.replacement, Some(&saved), None)
        .await
        .unwrap();
    let tip = outcome.tip.expect("fresh unpublished work must be recorded");
    assert_ne!(tip.commit_id, saved.commit_id);
    assert!(names(&repo).contains("preserved/exec_hidden_fresh"));
    assert!(
        outcome.inspect.is_none(),
        "abandoning restaged work and starting a new unpublished tip is routine; no inspect verdict"
    );
    assert!(
        restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
            .await
            .unwrap()
            .is_some()
    );
    assert!(!repo.replacement.join("work").exists());
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("fresh")).unwrap(),
        "new unpublished"
    );
}

#[tokio::test]
async fn historical_tip_does_not_snapshot_a_reassigned_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_reassigned", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("ours.txt"), "reaped worker edits").unwrap();
    let ours = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    let boundary = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    JjRepo::run(&repo.worker, &["new", "main", "-m", "Unrelated holder stack"]);
    std::fs::write(repo.worker.join("theirs.txt"), "other holder's unpublished").unwrap();
    let theirs = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    assert_ne!(ours.trim(), theirs.trim());
    let outcome = preserve_from(
        &LocalJj,
        &record,
        &repo.worker,
        None,
        None,
        WorkspaceTipSource::LeaseBoundary {
            unix_millis: boundary,
            ownership: BoundaryOwnership::Reassigned,
        },
    )
    .await
    .unwrap();
    assert!(
        outcome.inspect.is_none(),
        "a reassigned workspace's own stack is not reported against this execution: {outcome:?}"
    );
    let tip = outcome
        .tip
        .expect("historical lookup must recover the reaped worker tip");
    assert_eq!(tip.commit_id, ours.trim());
    assert_ne!(tip.commit_id, theirs.trim());
    assert_eq!(
        JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]).trim(),
        theirs.trim(),
        "the other holder's stack must not be rewritten"
    );
    assert_eq!(
        std::fs::read_to_string(repo.worker.join("theirs.txt")).unwrap(),
        "other holder's unpublished"
    );
}

#[tokio::test]
async fn restore_reports_only_archives_it_created() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_legacy_archive", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("work"), "preserved work").unwrap();
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    JjRepo::run(&repo.worker, &["new", "main", "-m", "Legacy integrity archive"]);
    std::fs::write(repo.worker.join("legacy.txt"), "pointer-integrity archive").unwrap();
    let legacy = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    let archive = preserved_archive_name(&record.execution_id, legacy.trim());
    JjRepo::run(
        &repo.repo,
        &["bookmark", "set", &archive, "-r", legacy.trim(), "--allow-backwards"],
    );
    JjRepo::run(&repo.replacement, &["new", "main", "-m", "Current PR head"]);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    assert!(
        !report.unrestaged_unpublished.contains(&archive),
        "legacy integrity archives must not be reported as unrestaged variants: {}",
        report.unrestaged_unpublished
    );
}

async fn now_millis() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    now
}

fn tip_of_workspace(repo: &JjRepo) -> String {
    JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .trim()
        .to_owned()
}

fn commit_at(workspace: &std::path::Path, rev: &str) -> String {
    JjRepo::run(
        workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            rev,
            "-T",
            "commit_id",
        ],
    )
    .trim()
    .to_owned()
}

fn change_at(workspace: &std::path::Path, rev: &str) -> String {
    JjRepo::run(
        workspace,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            rev,
            "-T",
            "change_id",
        ],
    )
    .trim()
    .to_owned()
}

fn visible_change_commits(repo: &JjRepo, change_id: &str) -> String {
    JjRepo::run(
        &repo.repo,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            &format!("present({change_id}) & ~root()"),
            "-T",
            "commit_id ++ \"\\n\"",
        ],
    )
}

/// A store with many operations in which the workspace never resolves: the
/// journal is listed in full, but the walk may load only a bounded number of
/// operation views.
struct CountingViews {
    tip: String,
    loads: std::sync::atomic::AtomicUsize,
    /// Journal a `forget workspace` operation whose pre-forget view holds `tip`.
    forgotten: bool,
}

#[async_trait]
impl Jj for CountingViews {
    async fn run(&self, repo: &Path, args: &[&str]) -> Result<String> {
        if args.contains(&"--at-op") {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Ok(
                if args.contains(&"op1743") || (self.forgotten && args.contains(&"opForget-")) {
                    self.tip.clone()
                } else {
                    String::new()
                },
            );
        }
        if self.forgotten && args.iter().any(|arg| arg.contains("forget workspace")) {
            return Ok("1700000000 opForget\n".into());
        }
        if args.iter().any(|arg| arg.starts_with("time.end().format(\"%s.%f\")")) {
            return Ok((0..2_000)
                .map(|n| format!("{}.000000000 op{n}\n", 1_700_000_000 + n))
                .collect());
        }
        LocalJj.run(repo, args).await
    }

    async fn shared_repo(&self, workspace: &Path) -> Result<PathBuf> {
        LocalJj.shared_repo(workspace).await
    }
}

#[tokio::test]
async fn live_journal_walks_exhaust_with_an_error_that_keeps_the_lease() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_view_bound", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("work"), "work beyond the view budget").unwrap();
    let jj = CountingViews {
        tip: tip_of_workspace(&repo),
        loads: Default::default(),
        forgotten: false,
    };
    let error = preserve_from(
        &jj,
        &record,
        &repo.worker.join("gone"),
        None,
        None,
        WorkspaceTipSource::Live,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("exhausted"), "{error}");
    let loads = jj.loads.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        loads <= preserved::OP_VIEW_LOAD_LIMIT,
        "{loads} operation views were loaded"
    );
}

async fn lease_boundary_view_exhaustion_is_terminal_inspection(ownership: BoundaryOwnership) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_view_bound_inspect", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("work"), "work beyond the view budget").unwrap();
    let source = WorkspaceTipSource::LeaseBoundary {
        unix_millis: now_millis().await + 60_000,
        ownership,
    };
    let jj = CountingViews {
        tip: tip_of_workspace(&repo),
        loads: Default::default(),
        forgotten: false,
    };
    let outcome = preserve_from(&jj, &record, &repo.worker.join("gone"), None, None, source)
        .await
        .unwrap();
    assert!(outcome.tip.is_none(), "{ownership:?}: {outcome:?}");
    let inspect = outcome
        .inspect
        .as_ref()
        .unwrap_or_else(|| panic!("{ownership:?}: {outcome:?}"));
    assert!(inspect.reason.contains("exhausted"), "{ownership:?}: {inspect:?}");
    let first_loads = jj.loads.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        first_loads <= preserved::OP_VIEW_LOAD_LIMIT,
        "{ownership:?}: {first_loads} operation views were loaded"
    );
    let retry = preserve_from(&jj, &record, &repo.worker.join("gone"), None, None, source)
        .await
        .unwrap();
    assert!(
        retry
            .inspect
            .as_ref()
            .is_some_and(|item| item.reason.contains("exhausted"))
    );
}

#[tokio::test]
async fn reassigned_lease_boundary_view_exhaustion_is_terminal_inspection() {
    lease_boundary_view_exhaustion_is_terminal_inspection(BoundaryOwnership::Reassigned).await;
}

#[tokio::test]
async fn free_lease_boundary_view_exhaustion_is_terminal_inspection() {
    lease_boundary_view_exhaustion_is_terminal_inspection(BoundaryOwnership::FreeUnproven).await;
}

#[tokio::test]
async fn lease_boundary_view_exhaustion_still_finds_a_forgotten_workspace_tip() {
    for ownership in [BoundaryOwnership::Reassigned, BoundaryOwnership::FreeUnproven] {
        let dir = tempfile::tempdir().unwrap();
        let repo = fixture(dir.path());
        let record = create(&LocalJj, &repo.worker, "exec_view_bound_forgotten", "local")
            .await
            .unwrap();
        std::fs::write(repo.worker.join("work"), "work beyond the view budget").unwrap();
        JjRepo::run(&repo.worker, &["status"]);
        let jj = CountingViews {
            tip: tip_of_workspace(&repo),
            loads: Default::default(),
            forgotten: true,
        };
        let source = WorkspaceTipSource::LeaseBoundary {
            unix_millis: now_millis().await + 60_000,
            ownership,
        };
        let outcome = preserve_from(&jj, &record, &repo.worker.join("gone"), None, None, source)
            .await
            .unwrap();
        assert_eq!(
            outcome.tip.as_ref().map(|tip| tip.commit_id.as_str()),
            Some(jj.tip.as_str()),
            "{ownership:?}: {outcome:?}"
        );
        assert!(
            !outcome
                .inspect
                .as_ref()
                .is_some_and(|item| item.reason.contains("exhausted")),
            "{ownership:?}: {outcome:?}"
        );
    }
}

#[tokio::test]
async fn forgotten_tip_fallback_applies_ownership_guards_to_a_registered_dirty_workspace() {
    for ownership in [BoundaryOwnership::Reassigned, BoundaryOwnership::FreeUnproven] {
        for ancestor in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let repo = fixture(dir.path());
            let record = create(&LocalJj, &repo.worker, "exec_dirty_forgotten", "local")
                .await
                .unwrap();
            std::fs::write(repo.worker.join("ours"), "original work").unwrap();
            let parent = tip_of_workspace(&repo);
            if ancestor {
                JjRepo::run(&repo.worker, &["new", "-m", "Boundary child"]);
                std::fs::write(repo.worker.join("child"), "child work").unwrap();
            }
            let original = tip_of_workspace(&repo);
            if ancestor {
                JjRepo::run(&repo.worker, &["edit", parent.trim()]);
            }
            std::fs::write(repo.worker.join("theirs"), "later holder edits").unwrap();
            let jj = CountingViews {
                tip: original.clone(),
                loads: Default::default(),
                forgotten: true,
            };
            let source = WorkspaceTipSource::LeaseBoundary {
                unix_millis: now_millis().await,
                ownership,
            };
            let outcome = preserve_from(&jj, &record, &repo.worker, None, None, source)
                .await
                .unwrap();
            assert!(outcome.tip.is_none(), "{ownership:?}/{ancestor}: {outcome:?}");
            let inspect = outcome.inspect.unwrap();
            assert!(inspect.reason.contains(&original), "{inspect:?}");
            assert!(!inspect.reason.contains("exhausted"), "{inspect:?}");
            JjRepo::run(&repo.worker, &["new", "main"]);
            assert!(
                restore_preserved(&LocalJj, &record, &repo.replacement, None)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(!repo.replacement.join("theirs").exists());
        }
    }
}

#[tokio::test]
async fn unknown_boundary_resolves_nothing_and_raises_inspection() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_unknown_boundary", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("work"), "work").unwrap();
    let outcome = preserve_from(
        &LocalJj,
        &record,
        &repo.worker,
        None,
        None,
        WorkspaceTipSource::UnknownBoundary,
    )
    .await
    .unwrap();
    assert!(outcome.tip.is_none());
    assert!(outcome.inspect.is_some());
}

#[tokio::test]
async fn lease_boundary_never_snapshots_a_successors_edits() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_successor_edits", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("ours.txt"), "first holder").unwrap();
    JjRepo::snapshot(&repo.worker);
    let ours = tip_of_workspace(&repo);
    let boundary = now_millis().await;
    // A successor leases the workspace dirty, writes without running jj, and
    // releases: the registered tip is unchanged.
    std::fs::write(repo.worker.join("theirs.txt"), "successor edits").unwrap();
    let outcome = preserve_from(
        &LocalJj,
        &record,
        &repo.worker,
        None,
        None,
        WorkspaceTipSource::LeaseBoundary {
            unix_millis: boundary,
            ownership: BoundaryOwnership::Reassigned,
        },
    )
    .await
    .unwrap();
    // The boundary commit is still the working-copy commit, so the successor's
    // pending edits would be snapshotted into it by the next jj command. It is
    // reported by id and never bookmarked.
    assert!(outcome.tip.is_none(), "{outcome:?}");
    let inspect = outcome.inspect.as_ref().unwrap_or_else(|| panic!("{outcome:?}"));
    assert!(inspect.reason.contains(&ours), "{inspect:?}");
    let bookmarks = JjRepo::run(
        &repo.repo,
        &[
            "bookmark",
            "list",
            "-T",
            "name ++ \"\\n\"",
            "preserved/exec_successor_edits",
        ],
    );
    assert!(bookmarks.trim().is_empty(), "bookmarked {bookmarks}");
    // Cube's next claim snapshots the pending edits; nothing may follow them.
    JjRepo::run(&repo.worker, &["git", "fetch"]);
    JjRepo::run(&repo.worker, &["new", "main"]);
    let restored = restore_preserved(&LocalJj, &record, &repo.replacement, None)
        .await
        .unwrap();
    assert!(restored.is_none(), "{restored:?}");
    assert!(!repo.replacement.join("theirs.txt").exists());
}

fn free_unproven(boundary: i64) -> WorkspaceTipSource {
    WorkspaceTipSource::LeaseBoundary {
        unix_millis: boundary,
        ownership: BoundaryOwnership::FreeUnproven,
    }
}

/// A worker dies after its last confirmed lease boundary. Whatever it did
/// next on a later change, with no jj command between its last write and
/// teardown, must surface as an inspection item naming the live registered tip.
/// Pending edits on the boundary change itself are snapshotted by the engine
/// but never bookmarked, because their owner is unproven.
async fn work_after_the_boundary_is_reported_not_dropped(action: &str) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_post_boundary", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("first.txt"), "first").unwrap();
    JjRepo::snapshot(&repo.worker);
    let original = commit_at(&repo.worker, "@");
    let change_id = change_at(&repo.worker, "@");
    let boundary = now_millis().await;
    match action {
        "commit" => {
            JjRepo::run(&repo.worker, &["commit", "-m", "Later work"]);
            std::fs::write(repo.worker.join("later.txt"), "later").unwrap();
        }
        "abandon" => {
            JjRepo::run(&repo.worker, &["abandon", "@"]);
            std::fs::write(repo.worker.join("redo.txt"), "redo").unwrap();
        }
        "new" => {
            JjRepo::run(&repo.worker, &["new", "-m", "Newer change"]);
            std::fs::write(repo.worker.join("newer.txt"), "newer").unwrap();
        }
        _ => std::fs::write(repo.worker.join("first.txt"), "edited without any jj command").unwrap(),
    }
    let outcome = preserve_from(&LocalJj, &record, &repo.worker, None, None, free_unproven(boundary))
        .await
        .unwrap();
    if action == "edit" {
        // The engine's snapshot of the pending edits hides the boundary
        // commit; the successor's owner is unproven, so neither is bookmarked.
        assert!(outcome.tip.is_none(), "{outcome:?}");
        let inspect = outcome
            .inspect
            .as_ref()
            .unwrap_or_else(|| panic!("pending boundary edits must be inspected: {outcome:?}"));
        assert!(inspect.reason.contains(&original), "{inspect:?}");
        assert_eq!(inspect.reason.matches("unproven ownership").count(), 1, "{inspect:?}");
        assert!(!inspect.reason.contains("absent from the work resolved"), "{inspect:?}");
        let visible = visible_change_commits(&repo, &change_id);
        assert!(inspect.reason.contains(visible.trim()), "{inspect:?}");
        assert_ne!(visible.trim(), original);
        assert!(
            !super::preserved::commit_is_visible(&LocalJj, &repo.repo, &original)
                .await
                .unwrap()
        );
        let pointer = JjRepo::run(
            &repo.repo,
            &[
                "bookmark",
                "list",
                "-T",
                "name ++ \"\\n\"",
                "preserved/exec_post_boundary",
            ],
        );
        assert!(pointer.trim().is_empty(), "bookmarked {pointer}");
        return;
    }
    // Inspecting the live tip afterwards is safe: preservation has already
    // snapshotted the free workspace.
    let live = tip_of_workspace(&repo);
    let inspect = outcome
        .inspect
        .as_ref()
        .unwrap_or_else(|| panic!("{action}: post-boundary work was dropped silently: {outcome:?}"));
    assert_eq!(inspect.workspace_commit_id.as_deref(), Some(live.as_str()), "{action}");
    assert!(inspect.workspace_count >= Some(1), "{action}: {inspect:?}");
    assert!(inspect.reason.contains("lease boundary"), "{action}: {inspect:?}");
    // Reported work is never bookmarked as this execution's.
    let preserved = JjRepo::run(
        &repo.repo,
        &[
            "log",
            "--no-graph",
            "-r",
            &format!("present({})", revision(&preserved_name("exec_post_boundary"))),
            "-T",
            "commit_id",
        ],
    );
    assert_ne!(preserved.trim(), live, "{action}: live tip must not be bookmarked");
}

#[tokio::test]
async fn work_committed_after_the_boundary_is_reported_not_dropped() {
    work_after_the_boundary_is_reported_not_dropped("commit").await;
}

#[tokio::test]
async fn work_after_an_abandon_past_the_boundary_is_reported_not_dropped() {
    work_after_the_boundary_is_reported_not_dropped("abandon").await;
}

#[tokio::test]
async fn work_on_a_newer_change_past_the_boundary_is_reported_not_dropped() {
    work_after_the_boundary_is_reported_not_dropped("new").await;
}

#[tokio::test]
async fn edits_pending_at_the_boundary_are_inspected_not_dropped() {
    work_after_the_boundary_is_reported_not_dropped("edit").await;
}

#[tokio::test]
async fn dirty_ancestor_working_copy_does_not_revive_the_hidden_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_dirty_ancestor", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("a.txt"), "A").unwrap();
    JjRepo::snapshot(&repo.worker);
    let parent = commit_at(&repo.worker, "@");
    JjRepo::run(&repo.worker, &["new", "-m", "Boundary work"]);
    std::fs::write(repo.worker.join("b.txt"), "B").unwrap();
    JjRepo::snapshot(&repo.worker);
    let boundary_commit = commit_at(&repo.worker, "@");
    let change_id = change_at(&repo.worker, "@");
    let boundary = now_millis().await;
    JjRepo::run(&repo.worker, &["edit", &parent]);
    std::fs::write(repo.worker.join("a.txt"), "A dirty").unwrap();
    let outcome = preserve_from(&LocalJj, &record, &repo.worker, None, None, free_unproven(boundary))
        .await
        .unwrap();
    assert!(outcome.tip.is_none(), "{outcome:?}");
    let inspect = outcome
        .inspect
        .as_ref()
        .unwrap_or_else(|| panic!("hidden boundary rewrite must be inspected: {outcome:?}"));
    assert!(inspect.reason.contains(&boundary_commit), "{inspect:?}");
    let visible = visible_change_commits(&repo, &change_id);
    assert!(inspect.reason.contains(visible.trim()), "{inspect:?}");
    assert_ne!(visible.trim(), boundary_commit);
    assert!(
        !super::preserved::commit_is_visible(&LocalJj, &repo.repo, &boundary_commit)
            .await
            .unwrap(),
        "hidden original must not be revived"
    );
    let pointer = JjRepo::run(
        &repo.repo,
        &[
            "bookmark",
            "list",
            "-T",
            "name ++ \"\\n\"",
            "preserved/exec_dirty_ancestor",
        ],
    );
    assert!(pointer.trim().is_empty(), "bookmarked {pointer}");
}

#[tokio::test]
async fn dirty_boundary_then_cube_reset_does_not_silently_adopt_pending_edits() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_dirty_reset", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("first.txt"), "first").unwrap();
    JjRepo::snapshot(&repo.worker);
    let original = commit_at(&repo.worker, "@");
    let change_id = change_at(&repo.worker, "@");
    let boundary = now_millis().await;
    std::fs::write(repo.worker.join("first.txt"), "edited after the boundary").unwrap();
    let outcome = preserve_from(&LocalJj, &record, &repo.worker, None, None, free_unproven(boundary))
        .await
        .unwrap();
    assert!(outcome.tip.is_none(), "{outcome:?}");
    let inspect = outcome
        .inspect
        .as_ref()
        .unwrap_or_else(|| panic!("pending boundary edits must be inspected: {outcome:?}"));
    assert!(inspect.reason.contains(&original), "{inspect:?}");
    let successor = visible_change_commits(&repo, &change_id);
    assert!(inspect.reason.contains(successor.trim()), "{inspect:?}");
    let list = |repo: &JjRepo| {
        JjRepo::run(
            &repo.repo,
            &[
                "bookmark",
                "list",
                "-T",
                "name ++ \"\\n\"",
                "preserved/exec_dirty_reset",
            ],
        )
    };
    assert!(list(&repo).trim().is_empty());
    JjRepo::run(&repo.worker, &["new", "main@origin"]);
    assert!(list(&repo).trim().is_empty(), "cube reset must not create a pointer");
    let restored = restore_preserved(&LocalJj, &record, &repo.replacement, None)
        .await
        .unwrap();
    assert!(restored.is_none(), "{restored:?}");
    assert!(!repo.replacement.join("first.txt").exists());
}

#[tokio::test]
async fn a_reassigned_workspace_is_never_snapshotted_or_reported() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_reassigned_quiet", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("ours.txt"), "first holder").unwrap();
    JjRepo::snapshot(&repo.worker);
    let boundary = now_millis().await;
    JjRepo::run(&repo.worker, &["new", "main", "-m", "Other holder stack"]);
    std::fs::write(repo.worker.join("theirs.txt"), "other holder, unsnapshotted").unwrap();
    let before = JjRepo::run(
        &repo.repo,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n",
            "1",
            "-T",
            "id",
        ],
    );
    let outcome = preserve_from(
        &LocalJj,
        &record,
        &repo.worker,
        None,
        None,
        WorkspaceTipSource::LeaseBoundary {
            unix_millis: boundary,
            ownership: BoundaryOwnership::Reassigned,
        },
    )
    .await
    .unwrap();
    assert!(outcome.inspect.is_none(), "{outcome:?}");
    assert_eq!(
        JjRepo::run(
            &repo.repo,
            &[
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "-n",
                "2",
                "-T",
                "id ++ \"\\n\""
            ]
        )
        .lines()
        .nth(1),
        Some(before.trim()),
        "teardown of a reassigned workspace may bookmark but must not snapshot its working copy"
    );
}

/// A successor that inherits the boundary change, edits it and runs any jj
/// command rewrites it under the same change id. That rewrite is the
/// successor's work: it is never bookmarked as this execution's.
async fn a_successors_rewrite_of_the_inherited_change_is_not_adopted(
    ownership: BoundaryOwnership,
    successor_runs_jj: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_inherited_rewrite", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("ours.txt"), "first holder").unwrap();
    JjRepo::snapshot(&repo.worker);
    let original = commit_at(&repo.worker, "@");
    let boundary = now_millis().await;
    std::fs::write(repo.worker.join("theirs.txt"), "successor edits").unwrap();
    if successor_runs_jj {
        JjRepo::snapshot(&repo.worker);
    }
    let outcome = preserve_from(
        &LocalJj,
        &record,
        &repo.worker,
        None,
        None,
        WorkspaceTipSource::LeaseBoundary {
            unix_millis: boundary,
            ownership,
        },
    )
    .await
    .unwrap();
    let label = format!("{ownership:?} jj={successor_runs_jj}");
    let preserved = JjRepo::run(
        &repo.repo,
        &[
            "bookmark",
            "list",
            "-T",
            "name ++ \"\\n\"",
            "preserved/exec_inherited_rewrite",
        ],
    );
    // Whoever rewrote it, the inherited change is never bookmarked as
    // this execution's, and the boundary commit is named by id.
    assert!(preserved.trim().is_empty(), "{label}: bookmarked {preserved}");
    assert!(outcome.tip.is_none(), "{label}: {outcome:?}");
    let inspect = outcome
        .inspect
        .as_ref()
        .unwrap_or_else(|| panic!("{label}: {outcome:?}"));
    assert!(inspect.workspace_count >= Some(1), "{label}: {inspect:?}");
    if !successor_runs_jj {
        assert!(inspect.reason.contains(&original), "{label}: {inspect:?}");
    }
}

#[tokio::test]
async fn a_reassigned_successors_jj_rewrite_of_the_inherited_change_is_not_adopted() {
    a_successors_rewrite_of_the_inherited_change_is_not_adopted(BoundaryOwnership::Reassigned, true).await;
}

#[tokio::test]
async fn a_reassigned_successors_pending_edits_on_the_inherited_change_are_not_adopted() {
    a_successors_rewrite_of_the_inherited_change_is_not_adopted(BoundaryOwnership::Reassigned, false).await;
}

#[tokio::test]
async fn an_unproven_successors_jj_rewrite_of_the_inherited_change_is_not_adopted() {
    a_successors_rewrite_of_the_inherited_change_is_not_adopted(BoundaryOwnership::FreeUnproven, true).await;
}

#[tokio::test]
async fn an_unproven_successors_pending_edits_are_snapshotted_and_inspected() {
    a_successors_rewrite_of_the_inherited_change_is_not_adopted(BoundaryOwnership::FreeUnproven, false).await;
}

#[tokio::test]
async fn unpublished_amendment_of_a_pushed_change_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let record = create(&LocalJj, &repo.worker, "exec_amended_push", "local")
        .await
        .unwrap();
    std::fs::write(repo.worker.join("work"), "pushed").unwrap();
    JjRepo::run(&repo.worker, &["describe", "-m", "Pushed work"]);
    JjRepo::run(&repo.worker, &["bookmark", "set", "published", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    std::fs::write(repo.worker.join("work"), "pushed then amended").unwrap();
    JjRepo::snapshot(&repo.worker);
    let amended = tip_of_workspace(&repo);
    let boundary = now_millis().await;
    JjRepo::run(&repo.worker, &["new", "main"]);
    let outcome = preserve_from(
        &LocalJj,
        &record,
        &repo.worker,
        None,
        None,
        WorkspaceTipSource::LeaseBoundary {
            unix_millis: boundary,
            ownership: BoundaryOwnership::Reassigned,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.tip.as_ref().map(|tip| tip.commit_id.as_str()),
        Some(amended.as_str())
    );
    let preserved = JjRepo::run(
        &repo.repo,
        &[
            "log",
            "--no-graph",
            "-r",
            &revision(&preserved_name("exec_amended_push")),
            "-T",
            "commit_id",
        ],
    );
    assert_eq!(preserved.trim(), amended);
}

#[tokio::test]
async fn conflict_resolution_preserved_across_retries_keeps_rebased_stack_on_main_and_advances_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());

    // Build a two-commit PR branch (`pr-branch`) on the initial `main`.
    JjRepo::run(&repo.worker, &["new", "main", "-m", "PR commit 1"]);
    std::fs::write(repo.worker.join("conflict.txt"), "from pr commit 1\n").unwrap();
    JjRepo::run(&repo.worker, &["new", "-m", "PR commit 2"]);
    std::fs::write(repo.worker.join("feature.txt"), "from pr commit 2\n").unwrap();
    JjRepo::snapshot(&repo.worker);
    JjRepo::run(&repo.worker, &["bookmark", "set", "pr-branch", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    let pr_head_sha = JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", "pr-branch", "-T", "commit_id"])
        .trim()
        .to_owned();

    // Advance `main` with a conflicting edit on `conflict.txt`.
    JjRepo::run(&repo.worker, &["new", "main", "-m", "Main base 1"]);
    std::fs::write(repo.worker.join("conflict.txt"), "from main base 1\n").unwrap();
    JjRepo::snapshot(&repo.worker);
    JjRepo::run(&repo.worker, &["bookmark", "set", "main", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    let base_1 = JjRepo::run(
        &repo.repo,
        &["log", "--no-graph", "-r", "main@origin", "-T", "commit_id"],
    )
    .trim()
    .to_owned();

    // Attempt 1 (`exec_conflict_1`): positioned on the unpushed `pr-branch`,
    // rebases the two-commit stack onto `main@origin`, resolves the conflict,
    // and exits without pushing.
    JjRepo::run(&repo.worker, &["new", "pr-branch"]);
    let record_1 = create_from(
        &LocalJj,
        &repo.worker,
        "exec_conflict_1",
        "local",
        None,
        Some(&pr_head_sha),
    )
    .await
    .unwrap();
    assert_eq!(record_1.base_commit.as_deref(), Some(pr_head_sha.as_str()));

    JjRepo::run(
        &repo.worker,
        &[
            "rebase",
            "--ignore-immutable",
            "-s",
            "roots(trunk()..pr-branch)",
            "-d",
            "main@origin",
        ],
    );
    let rebased_c1 = JjRepo::run(
        &repo.worker,
        &["log", "--no-graph", "-r", "roots(main@origin..@)", "-T", "change_id"],
    )
    .trim()
    .to_owned();
    let tip_change = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@-", "-T", "change_id"])
        .trim()
        .to_owned();
    JjRepo::run(&repo.worker, &["edit", "--ignore-immutable", &rebased_c1]);
    std::fs::write(
        repo.worker.join("conflict.txt"),
        "resolved: main base 1 + pr commit 1\n",
    )
    .unwrap();
    JjRepo::snapshot(&repo.worker);
    JjRepo::run(&repo.worker, &["new", &tip_change]);

    // Reset the local `pr-branch` bookmark back to `pr-branch@origin` so the
    // shared store matches a worker that never pushed to GitHub (`pr-branch` on
    // origin is still `pr_head_sha`).
    JjRepo::run(
        &repo.worker,
        &["bookmark", "set", "pr-branch", "-r", &pr_head_sha, "--allow-backwards"],
    );
    let saved_1 = preserve(&LocalJj, &record_1, &repo.worker, None, None)
        .await
        .unwrap()
        .tip
        .expect("resolved stack must be preserved");
    assert_eq!(saved_1.count, 2);

    // Attempt 2 (`exec_conflict_2`) on unchanged `main` (`base_1`): Cube
    // positions `replacement` onto the still-unrebased `pr-branch`, then
    // `restore_preserved` resumes `preserved/exec_conflict_1`.
    JjRepo::run(&repo.replacement, &["new", "pr-branch"]);
    let report_2 = restore_preserved(&LocalJj, &record_1, &repo.replacement, Some(&saved_1))
        .await
        .unwrap()
        .expect("must restore preserved conflict resolution");
    assert_eq!(report_2.base_sha, base_1);
    assert_eq!(report_2.inherited_base.as_deref(), Some(pr_head_sha.as_str()));

    let conflicts_2 = JjRepo::run(
        &repo.replacement,
        &["log", "--no-graph", "-r", "main@origin..@", "-T", "conflict ++ \"\\n\""],
    );
    assert!(
        !conflicts_2.lines().any(|line| line.trim() == "true"),
        "restored stack must stay conflict-free: {conflicts_2}"
    );
    let ancestor_main = JjRepo::run(
        &repo.replacement,
        &["log", "--no-graph", "-r", "main@origin & ::@", "-T", "commit_id"],
    );
    assert_eq!(
        ancestor_main.trim(),
        base_1,
        "restored stack must remain based on main@origin, not replayed back onto the stale PR head"
    );
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("conflict.txt")).unwrap(),
        "resolved: main base 1 + pr commit 1\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("feature.txt")).unwrap(),
        "from pr commit 2\n"
    );

    // Attempt 2 also exits without pushing; its bookmark record keeps the PR
    // head floor so preservation chains across a third retry.
    let record_2 = create_from(
        &LocalJj,
        &repo.replacement,
        "exec_conflict_2",
        "local",
        Some(&record_1),
        report_2.inherited_base.as_deref(),
    )
    .await
    .unwrap();
    assert_eq!(record_2.base_commit.as_deref(), Some(pr_head_sha.as_str()));
    let saved_2 = preserve(&LocalJj, &record_2, &repo.replacement, None, None)
        .await
        .unwrap()
        .tip
        .expect("chained attempt must still preserve resolved stack");

    // Now `main` advances further (`base_2`, fixing an unrelated failure on main).
    JjRepo::run(&repo.worker, &["new", "main", "-m", "Main base 2 fix"]);
    std::fs::write(repo.worker.join("unrelated_main.txt"), "fixed on main\n").unwrap();
    JjRepo::snapshot(&repo.worker);
    JjRepo::run(&repo.worker, &["bookmark", "set", "main", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    // Fetch only `main` so the self-origin fixture does not import local
    // `preserved/*` bookmarks as `@origin` remote bookmarks.
    JjRepo::run(&repo.repo, &["git", "fetch", "--branch", "main"]);
    let base_2 = JjRepo::run(
        &repo.repo,
        &["log", "--no-graph", "-r", "main@origin", "-T", "commit_id"],
    )
    .trim()
    .to_owned();
    assert_ne!(base_2, base_1);

    // Attempt 3 (`exec_conflict_3`): positioned on `pr-branch` again, restores
    // `preserved/exec_conflict_2` and automatically rebases the already-resolved
    // stack from `base_1` onto `base_2` with zero conflicts.
    JjRepo::run(&repo.worker, &["new", "pr-branch"]);
    let report_3 = restore_preserved(&LocalJj, &record_2, &repo.worker, Some(&saved_2))
        .await
        .unwrap()
        .expect("must restore and advance onto moved main");
    assert_eq!(report_3.base_sha, base_2);
    let conflicts_3 = JjRepo::run(
        &repo.worker,
        &["log", "--no-graph", "-r", "main@origin..@", "-T", "conflict ++ \"\\n\""],
    );
    assert!(
        !conflicts_3.lines().any(|line| line.trim() == "true"),
        "rebased preserved stack on advanced main must have no conflicts: {conflicts_3}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.worker.join("conflict.txt")).unwrap(),
        "resolved: main base 1 + pr commit 1\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.worker.join("feature.txt")).unwrap(),
        "from pr commit 2\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.worker.join("unrelated_main.txt")).unwrap(),
        "fixed on main\n"
    );
}

#[tokio::test]
async fn non_conflict_restore_without_trunk_rebase_keeps_pr_bound_false_and_restages_onto_base() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    // Advance `main` ahead of the PR branch so `trunk() != pr-review-branch`.
    let origin_base = JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", "main", "-T", "commit_id"])
        .trim()
        .to_owned();
    JjRepo::run(&repo.worker, &["new", &origin_base, "-m", "pr base commit"]);
    std::fs::write(repo.worker.join("pr.txt"), "pr work\n").unwrap();
    JjRepo::snapshot(&repo.worker);
    JjRepo::run(&repo.worker, &["bookmark", "create", "pr-review-branch", "-r", "@"]);
    let pr_head = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .trim()
        .to_owned();
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch", "--branch", "pr-review-branch"]);

    // Advance `main` on origin independently.
    JjRepo::run(&repo.worker, &["new", &origin_base, "-m", "later main commit"]);
    std::fs::write(repo.worker.join("main_later.txt"), "later\n").unwrap();
    JjRepo::snapshot(&repo.worker);
    JjRepo::run(&repo.worker, &["bookmark", "set", "main", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch", "--branch", "main"]);

    // A non-conflict revision worker starts on `pr-review-branch` and commits
    // a follow-up edit without rebasing onto `main`.
    JjRepo::run(&repo.worker, &["new", "pr-review-branch"]);
    let record = create_from(
        &LocalJj,
        &repo.worker,
        "exec_non_conflict",
        "local",
        None,
        Some(&pr_head),
    )
    .await
    .unwrap();
    JjRepo::run(&repo.worker, &["describe", "-m", "address review comment"]);
    std::fs::write(repo.worker.join("review.txt"), "fixed\n").unwrap();
    JjRepo::snapshot(&repo.worker);
    let saved = preserve(&LocalJj, &record, &repo.worker, None, None)
        .await
        .unwrap()
        .tip
        .expect("unpublished review commit must preserve");

    // Restoring in a replacement workspace positioned on `pr-review-branch`
    // must keep `pr_bound == false` and restage onto `pr_head` (not `trunk()`).
    JjRepo::run(&repo.replacement, &["new", "pr-review-branch"]);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .expect("must restore non-conflict work");
    assert!(
        !report.pr_bound,
        "unrebased PR-positioned restore must keep pr_bound = false"
    );
    assert_eq!(report.base_sha, pr_head);
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("review.txt")).unwrap(),
        "fixed\n"
    );
}

/// A run pushed its commit, kept amending it with `amend`, and was cut off;
/// its successor is positioned on the pushed PR head. Returns the restore
/// report, the pushed commit and its change id.
async fn restore_onto_pushed_commit(repo: &JjRepo, amend: impl FnOnce(&JjRepo)) -> (RestoreReport, String, String) {
    let record = create(&LocalJj, &repo.worker, "exec_cut_off", "local").await.unwrap();
    std::fs::write(repo.worker.join("work"), "pushed").unwrap();
    JjRepo::run(&repo.worker, &["describe", "-m", "Pushed work"]);
    JjRepo::run(&repo.worker, &["bookmark", "set", "published", "-r", "@"]);
    JjRepo::run(&repo.worker, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    let pushed = commit_at(&repo.worker, "published@origin");
    let change = JjRepo::run(&repo.worker, &["log", "--no-graph", "-r", &pushed, "-T", "change_id"]);
    // The run kept amending its pushed commit, which this store treats as
    // immutable once fetched.
    JjRepo::run(&repo.worker, &["--ignore-immutable", "edit", &pushed]);
    amend(repo);
    let saved = preserve_tip(&LocalJj, &record, &repo.worker).await.unwrap().unwrap();
    assert_eq!(
        saved.change_id, change,
        "the preserved amendment keeps the pushed change id"
    );
    JjRepo::run(&repo.replacement, &["new", &pushed]);
    let report = restore_preserved(&LocalJj, &record, &repo.replacement, Some(&saved))
        .await
        .unwrap()
        .unwrap();
    (report, pushed, change)
}

fn visible_commits_of(repo: &JjRepo, change: &str) -> Vec<String> {
    JjRepo::run(
        &repo.repo,
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            &format!("present({change})"),
            "-T",
            "commit_id ++ \"\\n\"",
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

#[tokio::test]
async fn amendment_of_a_pushed_commit_is_restaged_as_its_successor_not_a_divergent_copy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(dir.path());
    let (report, pushed, change) = restore_onto_pushed_commit(&repo, |repo| {
        std::fs::write(repo.worker.join("work"), "pushed then amended").unwrap();
        JjRepo::run(&repo.worker, &["--ignore-immutable", "debug", "snapshot"]);
    })
    .await;

    assert_eq!(visible_commits_of(&repo, &change), std::slice::from_ref(&pushed));
    assert!(
        report.divergence_repairs.contains("restaged on"),
        "{}",
        report.divergence_repairs
    );
    assert!(report.conflicts.is_empty(), "{}", report.conflicts);
    let at = |template: &str| JjRepo::run(&repo.replacement, &["log", "--no-graph", "-r", "@", "-T", template]);
    assert_ne!(at("change_id"), change);
    assert_eq!(at("divergent"), "false");
    assert_eq!(at("description.first_line()"), "Pushed work");
    assert_eq!(
        JjRepo::run(&repo.replacement, &["log", "--no-graph", "-r", "@-", "-T", "commit_id"]),
        pushed
    );
    // Both patches survive: the pushed one below, the amendment on top.
    assert_eq!(
        std::fs::read_to_string(repo.replacement.join("work")).unwrap(),
        "pushed then amended"
    );
    assert_eq!(
        JjRepo::run(&repo.replacement, &["diff", "-r", "@", "--summary"]).trim(),
        "M work"
    );
    assert!(report.instructions().contains("fresh change id"));
}

mod divergence;
