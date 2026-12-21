use super::*;

/// Park a revision the way a finished failed run does: terminal execution,
/// `blocked` with a halt reason, no live writer left.
fn park_dead_writer(db: &WorkDb, revision_id: &str, reason: &str) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions
         SET status = 'failed'
         WHERE work_item_id = ?1
           AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')",
        [revision_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks
         SET status = 'blocked', blocked_reason = ?2, autostart = 0
         WHERE id = ?1",
        rusqlite::params![revision_id, reason],
    )
    .unwrap();
}

fn parent_review_section(db: &WorkDb, product_id: &str, parent_id: &str) -> Option<boss_protocol::ReviewSection> {
    db.get_work_tree(product_id)
        .unwrap()
        .chores
        .iter()
        .find(|c| c.id == parent_id)
        .expect("parent chore must be in the work tree")
        .review_section
}

fn ready_revision_execution(db: &WorkDb, revision_id: &str) -> WorkExecution {
    let executions = db.list_executions(Some(revision_id)).unwrap();
    let live: Vec<_> = executions.iter().filter(|e| !e.status.is_terminal()).collect();
    assert_eq!(
        live.len(),
        1,
        "expected one live revision execution, got {executions:?}"
    );
    assert_eq!(live[0].kind, ExecutionKind::RevisionImplementation);
    assert_eq!(live[0].status, ExecutionStatus::Ready);
    live[0].clone()
}

fn revision_row(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        other => panic!("expected a task row, got {other:?}"),
    }
}

/// Create two revisions while the first is still a live writer so the later
/// one is born with a real `blocks` edge and `blocked: dependency`.
fn later_revision_blocked_on_live_writer(db: &WorkDb, parent_id: &str) -> (Task, Task) {
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let first = db.create_revision(revision_input(parent_id), &checker).unwrap();
    let later = db.create_revision(revision_input(parent_id), &checker).unwrap();
    assert_eq!(later.status, TaskStatus::Blocked);
    assert_eq!(later.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(db.gating_prereqs_for(&later.id).unwrap(), vec![first.id.clone()]);
    (first, later)
}

/// A later revision is not gated on a dead worker_failed sibling, so it
/// dispatches and the parent leaves Review ▸ Blocked.
#[test]
fn later_revision_dispatches_past_dead_worker_failed_chain_tail() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-worker-failed")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-worker-failed");
    let pr_url = "https://github.com/spinyfin/mono/pull/6805";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let dead = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    park_dead_writer(&db, &dead.id, "worker_failed");

    assert_eq!(
        parent_review_section(&db, &product_id, &parent_id),
        Some(boss_protocol::ReviewSection::Blocked),
        "a lone worker_failed revision still marks the parent Review ▸ Blocked before a later writer exists"
    );

    let later = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    assert_eq!(
        later.status,
        TaskStatus::Todo,
        "a later revision must not be gated on a dead worker_failed sibling"
    );
    assert!(
        db.gating_prereqs_for(&later.id).unwrap().is_empty(),
        "no chain-tail edge onto the dead sibling"
    );
    let _ = ready_revision_execution(&db, &later.id);

    assert_eq!(
        parent_review_section(&db, &product_id, &parent_id),
        Some(boss_protocol::ReviewSection::InRevision),
        "a dispatched later revision must take the parent out of Review ▸ Blocked"
    );
}

/// A later revision is not gated on a `spawning_attempt_retired_unsuccessfully`
/// sibling with no live execution, so it dispatches.
#[test]
fn later_revision_dispatches_past_retired_spawning_attempt_chain_tail() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-retired-spawn")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-retired-spawn");
    let pr_url = "https://github.com/spinyfin/mono/pull/6806";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let dead = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    park_dead_writer(&db, &dead.id, "spawning_attempt_retired_unsuccessfully");

    let later = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    assert_eq!(later.status, TaskStatus::Todo);
    assert!(db.gating_prereqs_for(&later.id).unwrap().is_empty());
    let _ = ready_revision_execution(&db, &later.id);
}

/// A halted revision that still holds a non-terminal execution remains a
/// live writer, so the next revision still serialises behind it.
#[test]
fn chain_tail_still_gates_on_worker_failed_revision_with_live_execution() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-live-exec")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-live-exec");
    let pr_url = "https://github.com/spinyfin/mono/pull/6807";
    let parent_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let halted = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&halted.id],
        )
        .unwrap();
    let live = db.list_executions(Some(&halted.id)).unwrap();
    assert!(
        live.iter().any(|e| !e.status.is_terminal()),
        "precondition: the halted row still has a live execution"
    );

    let later = db.create_revision(revision_input(&parent_id), &checker).unwrap();
    assert_eq!(later.status, TaskStatus::Blocked);
    assert_eq!(later.blocked_reason.as_deref(), Some("dependency"));
    assert_eq!(db.gating_prereqs_for(&later.id).unwrap(), vec![halted.id]);
}

/// Mutual-block shape: parent `in_review` with green CI, a later revision
/// already `blocked: dependency` on a sibling that then dead-halts as
/// `worker_failed`. The persisted edge stops gating, the unblock path
/// dispatches the later revision, and the parent leaves Review ▸ Blocked.
#[test]
fn already_blocked_later_revision_unblocks_when_sibling_worker_fails() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-recover-worker-failed")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-recover-worker-failed");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/6808");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();

    let (first, later) = later_revision_blocked_on_live_writer(&db, &parent_id);
    let first_exec = ready_revision_execution(&db, &first.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&first_exec.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&first.id])
        .unwrap();
    db.record_worker_failure(&first_exec.id, "worker exited before producing a commit")
        .unwrap();

    assert!(
        db.gating_prereqs_for(&later.id).unwrap().is_empty(),
        "a dead worker_failed sibling must not keep gating a same-chain later revision"
    );
    let later = revision_row(&db, &later.id);
    assert_eq!(later.status, TaskStatus::Todo);
    assert!(later.blocked_reason.is_none());
    let _ = ready_revision_execution(&db, &later.id);
    assert_eq!(
        parent_review_section(&db, &product_id, &parent_id),
        Some(boss_protocol::ReviewSection::InRevision),
        "a dispatched later revision must take the parent out of Review ▸ Blocked"
    );
}

/// Same recovery for `spawning_attempt_retired_unsuccessfully`: park the
/// live writer after the later revision is already `blocked: dependency`,
/// then the dep-unblock path makes the later revision dispatchable.
#[test]
fn already_blocked_later_revision_unblocks_when_sibling_spawn_retires() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-recover-retired-spawn")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-recover-retired-spawn");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/6809");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks
             SET ci_required_state = 'success', pr_mergeable_state = 'mergeable'
             WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();

    let (first, later) = later_revision_blocked_on_live_writer(&db, &parent_id);
    park_dead_writer(&db, &first.id, "spawning_attempt_retired_unsuccessfully");
    assert!(db.gating_prereqs_for(&later.id).unwrap().is_empty());
    assert!(
        db.try_unblock_dependency_if_resolved(&later.id).unwrap(),
        "dep-unblock must release a later revision gated only on a dead-halted sibling"
    );
    let later = revision_row(&db, &later.id);
    assert_eq!(later.status, TaskStatus::Todo);
    let _ = ready_revision_execution(&db, &later.id);
    assert_eq!(
        parent_review_section(&db, &product_id, &parent_id),
        Some(boss_protocol::ReviewSection::InRevision)
    );
}

/// A sibling that is `blocked: worker_failed` but still holds a live
/// execution remains a live writer, so an already-gated later revision
/// stays `blocked: dependency`.
#[test]
fn already_blocked_later_revision_stays_gated_while_sibling_execution_is_live() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-recover-live-exec")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-recover-live-exec");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/6810");

    let (first, later) = later_revision_blocked_on_live_writer(&db, &parent_id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
    assert!(
        db.list_executions(Some(&first.id))
            .unwrap()
            .iter()
            .any(|e| !e.status.is_terminal()),
        "precondition: the halted row still has a live execution"
    );
    assert_eq!(db.gating_prereqs_for(&later.id).unwrap(), vec![first.id]);
    assert!(!db.try_unblock_dependency_if_resolved(&later.id).unwrap());
    let later = revision_row(&db, &later.id);
    assert_eq!(later.status, TaskStatus::Blocked);
    assert_eq!(later.blocked_reason.as_deref(), Some("dependency"));
}

/// A dead writer is skipped even when the parent PR head is red. The later
/// revision dispatches; the parent stays in Review ▸ Blocked because of
/// the CI failure itself.
#[test]
fn later_revision_dispatches_past_dead_writer_when_parent_ci_is_red() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-red-ci")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-red-ci");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/6811");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'fail' WHERE id = ?1",
            [&parent_id],
        )
        .unwrap();

    let (first, later) = later_revision_blocked_on_live_writer(&db, &parent_id);
    park_dead_writer(&db, &first.id, "worker_failed");
    assert!(db.gating_prereqs_for(&later.id).unwrap().is_empty());
    assert!(db.try_unblock_dependency_if_resolved(&later.id).unwrap());
    let _ = ready_revision_execution(&db, &later.id);
    assert_eq!(
        parent_review_section(&db, &product_id, &parent_id),
        Some(boss_protocol::ReviewSection::InRevision),
        "the queued revision takes precedence over red CI"
    );
    let tree = db.get_work_tree(&product_id).unwrap();
    let parent = tree.chores.iter().find(|task| task.id == parent_id).unwrap();
    assert!(parent.review_blocked_reason.as_deref().unwrap().contains("CI failing"));
}

/// A dead writer is skipped when the parent has no recorded CI state.
#[test]
fn later_revision_dispatches_past_dead_writer_when_parent_ci_is_unknown() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-tail-unknown-ci")).unwrap();
    let product_id = make_revision_product(&db, "dead-tail-unknown-ci");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/6812");

    let (first, later) = later_revision_blocked_on_live_writer(&db, &parent_id);
    park_dead_writer(&db, &first.id, "worker_failed");
    assert!(db.gating_prereqs_for(&later.id).unwrap().is_empty());
    assert!(db.try_unblock_dependency_if_resolved(&later.id).unwrap());
    let _ = ready_revision_execution(&db, &later.id);
    assert_eq!(
        parent_review_section(&db, &product_id, &parent_id),
        Some(boss_protocol::ReviewSection::InRevision)
    );
}

/// Once the first revision pushes and settles in `in_review` (either via PR
/// completion or no-op completion), the second revision's same-chain `blocks`
/// edge is removed, it leaves `--blocked-by-deps`, and its execution promotes
/// to `ready` and can be claimed for dispatch. A subsequent revision created
/// afterwards starts ungated immediately.
#[test]
fn second_revision_dispatches_and_clears_edge_once_first_pushes_to_in_review() {
    for completion_mode in ["pushed", "noop"] {
        let db =
            crate::test_support::open_with_cached_schema(temp_db_path(&format!("rev-in-review-{completion_mode}")))
                .unwrap();
        let product_id = make_revision_product(&db, &format!("rev-in-review-{completion_mode}"));
        let pr_url = "https://github.com/spinyfin/mono/pull/6813";
        let parent_id = make_in_review_chore(&db, &product_id, pr_url);

        let (first, second) = later_revision_blocked_on_live_writer(&db, &parent_id);
        {
            let conn = db.connect().unwrap();
            assert!(
                crate::dep_helpers::compute_gated_work_item_ids(&conn)
                    .unwrap()
                    .contains(&second.id),
                "{completion_mode}: second revision is gated while first is live"
            );
        }

        let first_exec = ready_revision_execution(&db, &first.id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                [&first_exec.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&first.id])
            .unwrap();

        if completion_mode == "pushed" {
            db.record_worker_pr_completion(
                &first_exec.id,
                pr_url,
                Some("abc1234"),
                Some("Pushed revision fix"),
                WorkerPrCompletionTarget::InReview,
                None,
            )
            .unwrap()
            .expect("first revision completion");
        } else {
            db.record_worker_no_op_completion(&first_exec.id, "Already satisfied on branch", None)
                .unwrap()
                .expect("first revision noop completion");
        }

        assert_eq!(
            revision_row(&db, &first.id).status,
            if completion_mode == "pushed" {
                TaskStatus::InReview
            } else {
                TaskStatus::Done
            }
        );
        let second_after = revision_row(&db, &second.id);
        assert_eq!(
            second_after.status,
            TaskStatus::Todo,
            "{completion_mode}: second revision must unblock to todo"
        );
        assert!(second_after.blocked_reason.is_none());
        assert!(db.gating_prereqs_for(&second.id).unwrap().is_empty());

        let deps_after = db
            .list_dependencies(ListDependenciesInput {
                work_item: second.id.clone(),
                direction: Some(DependencyDirection::Prereqs),
            })
            .unwrap();
        assert!(
            deps_after.prerequisites.is_empty(),
            "{completion_mode}: satisfied same-chain prior-revision blocks edge must be cleared, got {deps_after:?}"
        );
        {
            let conn = db.connect().unwrap();
            assert!(
                !crate::dep_helpers::compute_gated_work_item_ids(&conn)
                    .unwrap()
                    .contains(&second.id),
                "{completion_mode}: second revision must not appear in compute_gated_work_item_ids"
            );
        }

        let second_exec = ready_revision_execution(&db, &second.id);
        assert_eq!(
            db.claim_execution_for_dispatch(&second_exec.id).unwrap(),
            DispatchClaimOutcome::Won,
            "{completion_mode}: second revision must win dispatch claim"
        );

        // Settle second to in_review as well and verify a third revision starts ungated.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&second_exec.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&second.id])
            .unwrap();

        let checker = FakePrStateChecker::always(PrOpenState::Open);
        let third = db.create_revision(revision_input(&parent_id), &checker).unwrap();
        assert_eq!(third.status, TaskStatus::Todo);
        assert!(
            db.list_dependencies(ListDependenciesInput {
                work_item: third.id.clone(),
                direction: Some(DependencyDirection::Prereqs),
            })
            .unwrap()
            .prerequisites
            .is_empty()
        );
        let _ = ready_revision_execution(&db, &third.id);
    }
}

/// Startup/sweep reconciliation clears pre-existing `blocks` edges onto
/// already-settled same-chain revisions while preserving edges onto another
/// chore's open PR.
#[test]
fn reconcile_same_chain_revision_edges_clears_stuck_prior_revision_without_touching_external_chore_pr_edge() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("reconcile-same-chain-edges")).unwrap();
    let product_id = make_revision_product(&db, "reconcile-same-chain-edges");
    let parent_a = make_chore_root(&db, &product_id, "Parent PR A");
    let parent_b = make_chore_root(&db, &product_id, "Parent PR B");
    let external_chore = make_chore_root(&db, &product_id, "External open PR chore");
    {
        let conn = db.connect().unwrap();
        for (id, url) in [
            (&parent_a, "https://github.com/spinyfin/mono/pull/6814"),
            (&parent_b, "https://github.com/spinyfin/mono/pull/6815"),
            (&external_chore, "https://github.com/spinyfin/mono/pull/6816"),
        ] {
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                rusqlite::params![id, url],
            )
            .unwrap();
        }
    }

    // Chain A: r_a2 is stuck solely behind an already-in_review r_a1.
    let (r_a1, r_a2) = later_revision_blocked_on_live_writer(&db, &parent_a);
    // Chain B: r_b2 has BOTH a stale edge to already-in_review r_b1 AND an
    // external prerequisite edge to `external_chore` (whose PR is still open).
    let (r_b1, r_b2) = later_revision_blocked_on_live_writer(&db, &parent_b);
    db.add_dependency(AddDependencyInput {
        dependent: r_b2.id.clone(),
        prerequisite: external_chore.clone(),
        relation: None,
    })
    .unwrap();

    // Simulate pre-existing DB state where r_a1 and r_b1 already pushed and
    // reached in_review without cleaning up their downstream edges.
    {
        let conn = db.connect().unwrap();
        for rev_id in [&r_a1.id, &r_b1.id] {
            conn.execute(
                "UPDATE work_executions SET status = 'completed' WHERE work_item_id = ?1",
                [rev_id],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [rev_id])
                .unwrap();
        }
    }

    let (edges_cleared, dependents_unblocked) = db.reconcile_same_chain_revision_edges().unwrap();
    assert_eq!(edges_cleared, 2, "both stale prior-revision edges must be cleared");
    assert_eq!(
        dependents_unblocked, 1,
        "only r_a2 unblocks; r_b2 still waits on external_chore"
    );

    // Chain A: r_a2 unblocked and ready, with zero remaining prerequisites.
    assert_eq!(revision_row(&db, &r_a2.id).status, TaskStatus::Todo);
    let _ = ready_revision_execution(&db, &r_a2.id);
    assert!(
        db.list_dependencies(ListDependenciesInput {
            work_item: r_a2.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap()
        .prerequisites
        .is_empty()
    );

    // Chain B: prior-revision edge r_b1 is gone, external_chore edge remains intact.
    let b2_prereqs = db
        .list_dependencies(ListDependenciesInput {
            work_item: r_b2.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap()
        .prerequisites;
    assert_eq!(b2_prereqs.len(), 1);
    assert_eq!(b2_prereqs[0].prerequisite_id, external_chore);
    assert_eq!(revision_row(&db, &r_b2.id).status, TaskStatus::Blocked);
    assert_eq!(
        revision_row(&db, &r_b2.id).blocked_reason.as_deref(),
        Some("dependency")
    );
}

/// A dead-halted `blocked` prerequisite revision can still be revived later
/// (for example via a resume answer), so `reconcile_same_chain_revision_edges`
/// must NOT delete its persisted `blocks` edge; it remains non-gating via
/// `dead_same_chain_revision_writer` in `gating_prereqs_for`.
#[test]
fn dead_halted_blocked_prerequisite_edge_is_not_deleted_by_reconciliation() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("dead-halted-edge-preserved")).unwrap();
    let product_id = make_revision_product(&db, "dead-halted-edge-preserved");
    let parent_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/6817");

    let (first, second) = later_revision_blocked_on_live_writer(&db, &parent_id);
    park_dead_writer(&db, &first.id, "worker_failed");

    let (edges_cleared, _) = db.reconcile_same_chain_revision_edges().unwrap();
    assert_eq!(
        edges_cleared, 0,
        "dead-halted blocked prerequisite edge must be preserved rather than deleted"
    );
    assert!(
        db.gating_prereqs_for(&second.id).unwrap().is_empty(),
        "dead_same_chain_revision_writer still relaxes gating for the later revision"
    );
    let deps_after = db
        .list_dependencies(ListDependenciesInput {
            work_item: second.id.clone(),
            direction: Some(DependencyDirection::Prereqs),
        })
        .unwrap();
    assert_eq!(deps_after.prerequisites.len(), 1);
    assert_eq!(deps_after.prerequisites[0].prerequisite_id, first.id);
}
