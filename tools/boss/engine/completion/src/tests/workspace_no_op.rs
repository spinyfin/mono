//! Exercise the production verifier against an actual shared jj store.
use super::*;
use boss_engine_test_git::jj::JjRepo;

#[tokio::test]
async fn same_session_clean_tree_evidence_completes_after_shared_trunk_advances() {
    let workspace = tempdir().unwrap();
    let repo = JjRepo::with_origin(workspace.path());
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    // Evidence gathered in the worker session: the entire contribution is empty.
    assert!(
        JjRepo::run(
            &repo.worker,
            &["diff", "--from", "main@origin", "--to", "@", "--summary"]
        )
        .is_empty()
    );
    // A sibling's fetch advances the shared tracking bookmark after that check.
    JjRepo::run(&repo.repo, &["new", "main"]);
    std::fs::write(repo.repo.join("upstream.txt"), "another worker's change\n").unwrap();
    JjRepo::run(&repo.repo, &["bookmark", "set", "main", "-r", "@"]);
    JjRepo::run(&repo.repo, &["git", "export"]);
    JjRepo::run(&repo.repo, &["git", "fetch"]);
    // The remote tip is ahead of the clean workspace, so a direct comparison reports a difference.
    assert!(
        !JjRepo::run(
            &repo.worker,
            &["diff", "--from", "main@origin", "--to", "@", "--summary"]
        )
        .is_empty()
    );
    let (_dir, db, _product, chore, execution) = fixture(&repo.worker);
    declare_no_changes_needed(&db, &execution);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_workspace_diff_verifier(Arc::new(CommandWorkspaceDiffVerifier));
    assert_eq!(
        handler.on_stop(&execution).await,
        StopOutcome::NoChangesNeeded {
            work_item_id: chore.clone()
        }
    );
    let WorkItem::Chore(task) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(task.status, TaskStatus::Done);
    assert_eq!(db.get_execution(&execution).unwrap().status, ExecutionStatus::Completed);
}

#[tokio::test]
async fn actual_workspace_edits_and_committed_changes_refuse_no_op() {
    for committed in [false, true] {
        let workspace = tempdir().unwrap();
        let repo = JjRepo::new(workspace.path());
        // A prior clean result must not hide later writes in the same session.
        assert!(
            CommandWorkspaceDiffVerifier
                .is_workspace_contribution_empty(&repo.worker)
                .await
                .unwrap()
        );
        std::fs::write(repo.worker.join("pending.txt"), "unpublished work\n").unwrap();
        if committed {
            JjRepo::run(&repo.worker, &["commit", "-m", "Unpublished change"]);
        }
        let (_dir, db, _product, chore, execution) = fixture(&repo.worker);
        declare_no_changes_needed(&db, &execution);
        let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
        let handler = handler.with_workspace_diff_verifier(Arc::new(CommandWorkspaceDiffVerifier));
        assert_eq!(handler.on_stop(&execution).await, StopOutcome::AwaitingInput);
        let WorkItem::Chore(task) = db.get_work_item(&chore).unwrap() else {
            panic!("expected chore")
        };
        assert_eq!(task.status, TaskStatus::Active);
    }
}

#[tokio::test]
async fn unverified_no_changes_claim_without_repository_is_refused() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product, _chore, execution) = fixture(workspace.path());
    declare_no_changes_needed(&db, &execution);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler.with_workspace_diff_verifier(Arc::new(CommandWorkspaceDiffVerifier));
    assert_eq!(handler.on_stop(&execution).await, StopOutcome::AwaitingInput);
    assert!(db.get_execution(&execution).unwrap().status.is_live());
}

#[tokio::test]
async fn work_already_incorporated_upstream_remains_a_verified_no_op() {
    let workspace = tempdir().unwrap();
    let repo = JjRepo::new(workspace.path());
    std::fs::write(repo.worker.join("shipped.txt"), "already shipped\n").unwrap();
    JjRepo::run(&repo.worker, &["commit", "-m", "Completed implementation"]);
    JjRepo::run(&repo.repo, &["new", "main"]);
    std::fs::write(repo.repo.join("shipped.txt"), "already shipped\n").unwrap();
    JjRepo::run(&repo.repo, &["bookmark", "set", "main", "-r", "@"]);
    assert!(
        CommandWorkspaceDiffVerifier
            .is_workspace_contribution_empty(&repo.worker)
            .await
            .unwrap()
    );
}
