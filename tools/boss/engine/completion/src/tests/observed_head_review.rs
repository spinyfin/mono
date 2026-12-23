use super::delta_rereview::ModeAwareStubEnqueuer;
use super::*;
use crate::feature_flags::FeatureFlagsStore;
use crate::work::ReviewVerdictInput;

const PR: &str = "https://github.com/spinyfin/mono/pull/4381";

#[tokio::test]
async fn observed_head_replaces_parked_batch_unless_kill_switch_is_off() {
    for enabled in [true, false] {
        let (_dir, db, root, _) = setup(None, 1);
        db.set_metadata("review_batch_head_freshness", &enabled.to_string())
            .unwrap();
        let mut input = crate::review_batch_input_from_metadata(
            &db,
            &root,
            PR,
            serde_json::json!({
                "baseRefOid": "base", "headRefOid": "parked-head",
                "files": [{"path": "src/lib.rs"}], "additions": 10, "deletions": 1,
            }),
        )
        .unwrap();
        input.single_reviewer_light = true;
        let crate::work::ReviewBatchDispatch::Created { batch, executions } = db
            .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
            .unwrap()
        else {
            panic!("old head must have a batch")
        };
        db.connect().unwrap().execute(
            "UPDATE pr_review_batches SET quota_parked_reason = 'quota exhausted', quota_parked_until = 9999999999 WHERE id = ?1",
            [&batch.id],
        ).unwrap();
        let handler = integration_handler(db.clone(), PR)
            .with_enable_revision_triggered_reviews(true)
            .with_max_review_cycles(3)
            .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
        handler.reconcile_observed_head_review(&root, PR, "new", None).await;
        let current = db
            .review_batch_for_target(&root, boss_protocol::ReviewBatchPhase::PreMerge, "new")
            .unwrap();
        if enabled {
            assert_eq!(
                db.review_batch(&batch.id).unwrap().unwrap().status,
                boss_protocol::ReviewBatchStatus::Failed
            );
            assert_eq!(
                db.get_execution(&executions[0].id).unwrap().status,
                ExecutionStatus::Abandoned
            );
            assert_eq!(current.unwrap().status, boss_protocol::ReviewBatchStatus::Collecting);
        } else {
            assert!(current.is_none());
            assert!(
                db.review_batch(&batch.id)
                    .unwrap()
                    .unwrap()
                    .quota_parked_reason
                    .is_some()
            );
            assert!(!db.get_execution(&executions[0].id).unwrap().status.is_terminal());
        }
    }
}

#[tokio::test]
async fn an_equivalent_patch_skips_review_before_the_cycle_limit() {
    let (_dir, db, root, _) = setup(None, 3);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&root])
        .unwrap();
    let verifier = StubBranchVerifier::ok("branch");
    verifier.set_base_ref(Ok("main".into())).await;
    for head in ["old", "new"] {
        verifier
            .set_diff_signature("main", head, Ok("same authored patch".into()))
            .await;
    }
    let handler = integration_handler(db.clone(), PR)
        .with_enable_revision_triggered_reviews(true)
        .with_branch_verifier(verifier)
        .with_max_review_cycles(3)
        .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
    handler.reconcile_observed_head_review(&root, PR, "new", None).await;
    assert!(db.review_batches_for_cycle_root(&root).unwrap().is_empty());
    let outcome: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT gate_outcome FROM pr_review_verdicts WHERE work_item_id = ?1 AND head_sha = 'new'",
            [&root],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(outcome, "skipped_noop_clean");
    let item = db.get_work_item(&root).unwrap();
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = item else {
        panic!("expected a task")
    };
    assert_eq!(task.status, TaskStatus::InReview);
}

fn setup(source: Option<ExecutionKind>, cycle: i64) -> (TempDir, Arc<WorkDb>, String, String) {
    let workspace = tempdir().unwrap();
    let (dir, db, _, revision, producer) = revision_fixture(workspace.path(), PR, "old");
    let root = db.review_cycle_root_id(&revision);
    // Revision creation also queues an execution; the shared fixture starts a
    // separate one explicitly. Retire the unused writer as completion does.
    for execution in db.list_executions(Some(&revision)).unwrap() {
        if execution.id != producer && !execution.status.is_terminal() {
            db.mark_execution_redundant(&execution.id).unwrap();
        }
    }
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed', kind = ?2, pr_head_after = ?3 WHERE id = ?1",
            rusqlite::params![
                producer,
                source
                    .as_ref()
                    .map_or("revision_implementation".into(), ToString::to_string),
                source.as_ref().map(|_| "new")
            ],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'new' WHERE id = ?1", [&root])
        .unwrap();
    reviewed_at_old(&db, &root, cycle);
    (dir, db, root, producer)
}

/// Record that `root` has been through `cycle` review cycles, the newest a
/// completed review of `old`.
fn reviewed_at_old(db: &WorkDb, root: &str, cycle: i64) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET last_reviewed_sha = 'old', review_cycle = ?2 WHERE id = ?1",
            rusqlite::params![root, cycle],
        )
        .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    WorkDb::insert_review_verdict_in_tx(
        &db.connect().unwrap(),
        &review.id,
        root,
        &ReviewVerdictInput {
            head_sha: Some("old".into()),
            findings_count: 4,
            revision_warranted: false,
            gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn moved_heads_from_each_push_source_get_one_review_and_respect_the_cycle_cap() {
    for source in [
        None,
        Some(ExecutionKind::RevisionImplementation),
        Some(ExecutionKind::CiRemediation),
        Some(ExecutionKind::ConflictResolution),
    ] {
        for cycle in [1, 3] {
            let (_dir, db, root, _) = setup(source.clone(), cycle);
            let handler = integration_handler(db.clone(), PR)
                .with_enable_revision_triggered_reviews(true)
                .with_max_review_cycles(3)
                .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
            handler.reconcile_observed_head_review(&root, PR, "new", None).await;
            handler.reconcile_observed_head_review(&root, PR, "new", None).await;
            let batches = db.review_batches_for_cycle_root(&root).unwrap();
            if cycle < 3 {
                assert_eq!(batches.len(), 1, "source: {source:?}");
                assert_eq!(batches[0].target_sha, "new");
            } else {
                assert!(batches.is_empty(), "source: {source:?}");
                let outcome: String = db
                    .connect()
                    .unwrap()
                    .query_row(
                        "SELECT gate_outcome FROM pr_review_verdicts WHERE work_item_id = ?1 AND head_sha = 'new'",
                        [&root],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(outcome, "skipped_cycle_cap");
            }
        }
    }
}

#[tokio::test]
async fn reconciliation_waits_for_writers_and_recovers_on_a_later_probe() {
    let (_dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 1);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&producer],
        )
        .unwrap();
    let handler = integration_handler(db.clone(), PR)
        .with_enable_revision_triggered_reviews(true)
        .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));
    handler.reconcile_observed_head_review(&root, PR, "new", None).await;
    assert!(db.review_batches_for_cycle_root(&root).unwrap().is_empty());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&producer],
        )
        .unwrap();
    handler.reconcile_observed_head_review(&root, PR, "new", None).await;
    assert_eq!(db.review_batches_for_cycle_root(&root).unwrap().len(), 1);
}

#[test]
fn reconciliation_preserves_skips_parking_and_revision_review_switch() {
    let (_dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 1);
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", false)
            .unwrap()
            .is_none()
    );
    assert!(
        db.moved_head_review_candidate(&root, PR, "old", true)
            .unwrap()
            .is_none()
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = '1' WHERE id = ?1", [&root])
        .unwrap();
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", true)
            .unwrap()
            .is_none()
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET parked_at = NULL WHERE id = ?1", [&root])
        .unwrap();
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", true)
            .unwrap()
            .is_some()
    );
    db.record_settled_review_skip(
        &producer,
        &root,
        Some("new"),
        crate::work::REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        None,
        None,
    )
    .unwrap();
    assert!(
        db.moved_head_review_candidate(&root, PR, "new", true)
            .unwrap()
            .is_none()
    );
}

/// Feature flags with every family in the `single_review_pass` treatment, or
/// with the experiment off.
fn arm_flags(dir: &std::path::Path, treatment: bool) -> Arc<FeatureFlagsStore> {
    let flags = Arc::new(FeatureFlagsStore::new(dir.join("feature-flags.toml")));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::SINGLE_REVIEW_PASS_EXPERIMENT, treatment)
        .unwrap();
    flags
        .set(boss_feature_flags::SINGLE_REVIEW_PASS_AB_SPLIT_FLAG, false)
        .unwrap();
    flags
}

fn set_created_via(db: &WorkDb, task_id: &str, created_via: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET created_via = ?2 WHERE id = ?1",
            [task_id, created_via],
        )
        .unwrap();
}

/// Give `setup`'s producer the provenance of its task, and a finish time after
/// the review of `old`.
fn produced_by(db: &WorkDb, producer: &str, created_via: &str) {
    set_created_via(db, &db.get_execution(producer).unwrap().work_item_id, created_via);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET finished_at = '9999999999' WHERE id = ?1",
            [producer],
        )
        .unwrap();
}

/// The gate outcome recorded for `head`, if a review was skipped there.
fn outcome_at(db: &WorkDb, root: &str, head: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT MAX(gate_outcome) FROM pr_review_verdicts WHERE work_item_id = ?1 AND head_sha = ?2",
            [root, head],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn only_a_review_fix_head_goes_unreviewed_under_a_single_review_pass() {
    use ExecutionKind::{CiRemediation, RevisionImplementation};
    for (treatment, kind, created_via, reviewed) in [
        (false, RevisionImplementation, "pr_review:exec", true),
        (true, RevisionImplementation, "pr_review:exec", false),
        (true, RevisionImplementation, "pr_review:post_merge:exec", true),
        (true, RevisionImplementation, "cli", true),
        (true, CiRemediation, "ci-fix:attempt", true),
    ] {
        let flags_dir = tempdir().unwrap();
        let (_dir, db, root, producer) = setup(Some(kind), 1);
        produced_by(&db, &producer, created_via);
        // The fix head is comparable, so comparing it with itself would succeed.
        let verifier = StubBranchVerifier::ok("branch");
        verifier.set_base_ref(Ok("main".into())).await;
        for (head, diff) in [("old", "unfixed"), ("new", "fixed")] {
            verifier.set_diff_signature("main", head, Ok(diff.into())).await;
        }
        let handler = integration_handler(db.clone(), PR)
            .with_enable_revision_triggered_reviews(true)
            .with_feature_flags(arm_flags(flags_dir.path(), treatment))
            .with_branch_verifier(verifier)
            .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));

        handler.reconcile_observed_head_review(&root, PR, "new", None).await;

        let case = format!("treatment={treatment} created_via={created_via}");
        let batches = db.review_batches_for_cycle_root(&root).unwrap();
        assert_eq!(batches.len(), usize::from(reviewed), "{case}");
        if !reviewed {
            assert_eq!(
                outcome_at(&db, &root, "new").as_deref(),
                Some("skipped_cycle_cap"),
                "{case}"
            );
        }
    }
}

/// A later push is measured from the unreviewed fix in the treatment, so a
/// rebase of the fix stays unreviewed while a real change is reviewed.
#[tokio::test]
async fn a_later_push_is_compared_with_the_review_fix_head() {
    for (treatment, pushed, patch, reviewed) in [
        (false, "rebased", "fixed", true),
        (true, "rebased", "fixed", false),
        (false, "amended", "more", true),
        (true, "amended", "more", true),
    ] {
        let flags_dir = tempdir().unwrap();
        let (_dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 1);
        produced_by(&db, &producer, "pr_review:exec");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [&root, pushed])
            .unwrap();
        let verifier = StubBranchVerifier::ok("branch");
        verifier.set_base_ref(Ok("main".into())).await;
        for (head, diff) in [("old", "unfixed"), ("new", "fixed"), (pushed, patch)] {
            verifier.set_diff_signature("main", head, Ok(diff.into())).await;
        }
        let handler = integration_handler(db.clone(), PR)
            .with_enable_revision_triggered_reviews(true)
            .with_feature_flags(arm_flags(flags_dir.path(), treatment))
            .with_branch_verifier(verifier)
            .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new(pushed));

        handler.reconcile_observed_head_review(&root, PR, pushed, None).await;

        let case = format!("treatment={treatment} pushed={pushed}");
        let batches = db.review_batches_for_cycle_root(&root).unwrap();
        assert_eq!(batches.len(), usize::from(reviewed), "{case}");
        if !reviewed {
            assert_eq!(
                outcome_at(&db, &root, pushed).as_deref(),
                Some("skipped_noop"),
                "{case}"
            );
        }
    }
}

/// Both delivery paths: a declared completion and the Stop hook.
#[tokio::test]
async fn delivering_a_review_fix_admits_a_review_only_in_the_control_arm() {
    for declared in [true, false] {
        for treatment in [false, true] {
            let workspace = tempdir().unwrap();
            let flags_dir = tempdir().unwrap();
            let (_dir, db, _, revision, execution) = revision_fixture(workspace.path(), PR, "old");
            for other in db.list_executions(Some(&revision)).unwrap() {
                if other.id != execution && !other.status.is_terminal() {
                    db.mark_execution_redundant(&other.id).unwrap();
                }
            }
            set_created_via(&db, &revision, "pr_review:exec");
            let root = db.review_cycle_root_id(&revision);
            // A review fix always follows a completed review.
            reviewed_at_old(&db, &root, 1);
            let verifier = StubBranchVerifier::ok("boss/test");
            *verifier.fresh_head_oid_result.try_lock().unwrap() = Ok("new".to_owned());
            *verifier.head_oid_result.try_lock().unwrap() = Ok("new".to_owned());
            let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
                .handler
                .with_enable_revision_triggered_reviews(true)
                .with_feature_flags(arm_flags(flags_dir.path(), treatment))
                .with_branch_verifier(verifier)
                .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));

            if declared {
                report_pr_created(&db, &execution, PR);
                handler
                    .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
                    .await;
            } else {
                // Stop is recovery-only for a live undeclared worker. The hook
                // path still needs an applied pr-created proposal and run_done
                // stamp to complete.
                report_pr_created(&db, &execution, PR);
                crate::test_support::declare_delivered(&db, &execution);
                handler.on_stop(&execution).await;
            }
            // A declared delivery admits the review on a background task.
            for _ in 0..200 {
                if !db.review_batches_for_cycle_root(&root).unwrap().is_empty()
                    || outcome_at(&db, &root, "new").is_some()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }

            let case = format!("declared={declared} treatment={treatment}");
            let batches = db.review_batches_for_cycle_root(&root).unwrap();
            assert_eq!(batches.len(), usize::from(!treatment), "{case}");
            if treatment {
                assert_eq!(
                    outcome_at(&db, &root, "new").as_deref(),
                    Some("skipped_cycle_cap"),
                    "{case}"
                );
                let (WorkItem::Task(task) | WorkItem::Chore(task)) = db.get_work_item(&revision).unwrap() else {
                    panic!("expected a task")
                };
                assert_eq!(task.status, TaskStatus::InReview, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn active_merge_request_admits_review_at_cycle_cap_for_observed_head_and_delivery() {
    // 1. Observed-head reconciliation at `review_cycle >= max_review_cycles` (and under `single_review_pass`).
    for (has_merge_request, flag_enabled, expect_review) in
        [(false, true, false), (true, false, false), (true, true, true)]
    {
        let flags_dir = tempdir().unwrap();
        let (_dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 3);
        produced_by(&db, &producer, "pr_review:exec");
        db.set_merge_request_current_head_review(flag_enabled).unwrap();
        if has_merge_request {
            db.record_merge_intent(&root, PR, Some("old")).unwrap();
        }
        let flags = arm_flags(flags_dir.path(), true);
        flags
            .set(boss_feature_flags::MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG, flag_enabled)
            .unwrap();
        let verifier = StubBranchVerifier::ok("branch");
        verifier.set_base_ref(Ok("main".into())).await;
        for (head, diff) in [("old", "unfixed"), ("new", "fixed")] {
            verifier.set_diff_signature("main", head, Ok(diff.into())).await;
        }
        let handler = integration_handler(db.clone(), PR)
            .with_enable_revision_triggered_reviews(true)
            .with_max_review_cycles(3)
            .with_feature_flags(flags)
            .with_branch_verifier(verifier)
            .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));

        handler.reconcile_observed_head_review(&root, PR, "new", None).await;

        let case = format!("has_merge_request={has_merge_request} flag_enabled={flag_enabled}");
        let batches = db.review_batches_for_cycle_root(&root).unwrap();
        assert_eq!(batches.len(), usize::from(expect_review), "{case}");
        if expect_review {
            assert_eq!(batches[0].target_sha, "new", "{case}");
            assert_eq!(outcome_at(&db, &root, "new"), None, "{case}");
        } else {
            assert_eq!(
                outcome_at(&db, &root, "new").as_deref(),
                Some("skipped_cycle_cap"),
                "{case}"
            );
        }
    }

    // 2. Both revision delivery paths (`finalize_declared_run_done` and `on_stop`) at `review_cycle = 3`
    //    with `max_review_cycles = 3` and `single_review_pass` treatment enabled.
    for declared in [true, false] {
        let workspace = tempdir().unwrap();
        let flags_dir = tempdir().unwrap();
        let (_dir, db, _, revision, execution) = revision_fixture(workspace.path(), PR, "old");
        for other in db.list_executions(Some(&revision)).unwrap() {
            if other.id != execution && !other.status.is_terminal() {
                db.mark_execution_redundant(&other.id).unwrap();
            }
        }
        set_created_via(&db, &revision, "pr_review:exec");
        let root = db.review_cycle_root_id(&revision);
        reviewed_at_old(&db, &root, 3);
        db.record_merge_intent(&root, PR, Some("old")).unwrap();

        let verifier = StubBranchVerifier::ok("boss/test");
        *verifier.fresh_head_oid_result.try_lock().unwrap() = Ok("new".to_owned());
        *verifier.head_oid_result.try_lock().unwrap() = Ok("new".to_owned());
        let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
            .handler
            .with_enable_revision_triggered_reviews(true)
            .with_max_review_cycles(3)
            .with_feature_flags(arm_flags(flags_dir.path(), true))
            .with_branch_verifier(verifier)
            .with_review_batch_enqueuer(ModeAwareStubEnqueuer::new("new"));

        if declared {
            report_pr_created(&db, &execution, PR);
            handler
                .finalize_declared_run_done(&execution, boss_protocol::RunDoneOutcome::Delivered)
                .await;
        } else {
            // Under recovery-only enforcement an undeclared stop is deferred to
            // the backstop; this case exercises the stop path of a declared run.
            report_pr_created(&db, &execution, PR);
            crate::test_support::declare_delivered(&db, &execution);
            handler.on_stop(&execution).await;
        }
        for _ in 0..200 {
            if !db.review_batches_for_cycle_root(&root).unwrap().is_empty() || outcome_at(&db, &root, "new").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let case = format!("declared={declared}");
        let batches = db.review_batches_for_cycle_root(&root).unwrap();
        assert_eq!(batches.len(), 1, "{case}");
        assert_eq!(batches[0].target_sha, "new", "{case}");
        assert_eq!(outcome_at(&db, &root, "new"), None, "{case}");
        assert!(
            db.list_open_attention_items_of_kind("pr_review_cycle_bound")
                .unwrap()
                .is_empty(),
            "{case}"
        );
    }
}

#[tokio::test]
async fn observed_clean_rebase_approves_waiting_review_fix_and_requests_reconcile() {
    let (dir, db, root, producer) = setup(Some(ExecutionKind::RevisionImplementation), 1);
    let revision = db.get_execution(&producer).unwrap().work_item_id;
    db.record_merge_intent(&root, PR, Some("old")).unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE tasks SET created_via = 'pr_review:findings' WHERE id = ?1",
        [&revision],
    )
    .unwrap();
    conn.execute(
        "UPDATE merge_intents SET reason = 'waiting_for_review_fix', created_at = '1' WHERE work_item_id = ?1",
        [&root],
    )
    .unwrap();
    drop(conn);
    let verifier = StubBranchVerifier::ok("branch");
    verifier.set_base_ref(Ok("main".into())).await;
    for head in ["old", "new"] {
        verifier
            .set_diff_signature("main", head, Ok("same authored patch".into()))
            .await;
    }
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    flags
        .set(boss_feature_flags::MERGE_INTENT_KEEP_MINOR_REVIEW_FIX_FLAG, true)
        .unwrap();
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let publisher = harness.publisher.clone();
    let handler = harness
        .handler
        .with_feature_flags(flags)
        .with_enable_revision_triggered_reviews(true)
        .with_branch_verifier(verifier);
    handler.reconcile_observed_head_review(&root, PR, "new", None).await;
    let intent = db.active_merge_intent(&root, PR).unwrap().unwrap();
    assert_eq!(intent.approved_head_sha.as_deref(), Some("new"));
    assert_eq!(intent.reason, None);
    assert_eq!(*publisher.pr_reconcile_requests.lock().await, [PR.to_owned()]);
}
