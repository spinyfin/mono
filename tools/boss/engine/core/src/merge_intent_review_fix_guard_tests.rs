use super::*;

fn skipped_fix() -> ReviewFixScene {
    let scene = ReviewFixScene::new();
    let review = scene
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&scene.candidate.work_item_id)
                .kind(ExecutionKind::PrReview)
                .status(crate::work::ExecutionStatus::Running)
                .pr_url(PR)
                .build(),
        )
        .unwrap();
    scene
        .db
        .record_worker_pr_completion(
            &review.id,
            PR,
            Some(APPROVED),
            None,
            crate::work::WorkerPrCompletionTarget::InReview,
            Some(crate::work::ReviewVerdictInput {
                head_sha: Some(APPROVED.to_owned()),
                findings_count: 1,
                revision_warranted: true,
                gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            }),
        )
        .unwrap();
    let rev = scene.create_review_revision("prop_guards", "Review findings", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    let execution = scene
        .db
        .list_executions(Some(&rev.id))
        .unwrap()
        .into_iter()
        .find(|e| e.kind == ExecutionKind::RevisionImplementation)
        .unwrap();
    scene
        .db
        .record_settled_review_skip(
            &execution.id,
            &scene.candidate.work_item_id,
            Some(FIXED_1),
            crate::work::REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            None,
        )
        .unwrap();
    scene
}

fn approve(scene: &ReviewFixScene, reason: &str, keep_minor: bool, delta: bool) -> bool {
    scene
        .db
        .approve_merge_intent_after_trivial_review_fix_skip(
            &scene.candidate.work_item_id,
            PR,
            FIXED_1,
            Some(reason),
            keep_minor,
            delta,
        )
        .unwrap()
}

#[test]
fn review_fix_approval_obeys_each_reason_flag() {
    let scene = skipped_fix();
    assert!(!approve(&scene, "trivial_diff", false, true));
    let held = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX));
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET reason = 'awaiting_delta_review' WHERE id = ?1",
            [&held.id],
        )
        .unwrap();
    assert!(!approve(&scene, "trivial_diff", true, false));
    assert!(approve(&scene, "trivial_diff", false, true));
}

#[test]
fn review_fix_approval_preserves_blocked_parent_and_open_question_holds() {
    for question in [false, true] {
        let scene = skipped_fix();
        let id = &scene.candidate.work_item_id;
        let trunk = scene
            .db
            .insert_trunk_merge_intent(
                boss_work_db::TrunkMergeIntentInsertInput::builder()
                    .work_item_id(id)
                    .pr_url(PR)
                    .pr_number(4330)
                    .repo("spinyfin/mono")
                    .target_branch("main")
                    .initial_trunk_state("failed")
                    .build(),
            )
            .unwrap()
            .unwrap();
        let exec = scene.db.list_executions(None).unwrap().into_iter().next().unwrap();
        let conn = scene.db.connect().unwrap();
        conn.execute(
            "UPDATE products SET merge_mechanism = 'trunk_queue' WHERE id = ?1",
            [&scene.candidate.product_id],
        )
        .unwrap();
        if question {
            conn.execute("INSERT INTO operator_questions(id, work_item_id, execution_id, proposal_id, question_json, status, created_at)
                VALUES ('open_hold', ?1, ?2, 'proposal_hold', ?3, 'open', '1')", rusqlite::params![id, exec.id, serde_json::to_string(&boss_protocol::OperatorQuestion { text: "Keep the new fallback?".into(), answer_type: boss_protocol::OperatorAnswerType::YesNo, explanation: "A decision is needed.".into() }).unwrap()]).unwrap();
        } else {
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict' WHERE id = ?1",
                [id],
            )
            .unwrap();
        }
        drop(conn);
        assert!(!approve(&scene, "trivial_diff", true, true));
        let held = scene.db.active_merge_intent(id, PR).unwrap().unwrap();
        assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX));
        assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED));
        assert!(held.detail.unwrap().contains("remains held"));
        let parked = scene.db.get_active_trunk_merge_intent(id).unwrap().unwrap();
        assert_eq!(parked.id, trunk.id);
        assert_eq!(parked.last_trunk_state.as_deref(), Some("failed"));
    }
}

#[tokio::test]
async fn review_fix_pure_rebase_with_findings_stays_held_on_later_probe() {
    let scene = skipped_fix();
    assert!(!approve(&scene, "pure_rebase", true, true));
    let held = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    assert!(held.detail.unwrap().contains("does not resolve the findings"));
    let result = settle_with_options(
        &scene.db,
        &scene.candidate,
        &scene.executor,
        &UnconfiguredReviewer,
        true,
    )
    .await
    .unwrap();
    assert!(result.is_none());
    assert!(scene.executor.merges().is_empty());
    assert_eq!(
        scene
            .db
            .active_merge_intent(&scene.candidate.work_item_id, PR)
            .unwrap()
            .unwrap()
            .approved_head_sha
            .as_deref(),
        Some(APPROVED)
    );
}

#[tokio::test]
async fn review_fix_expired_retry_with_blocking_gate_does_not_rearm() {
    let scene = skipped_fix();
    let intent = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class)
        VALUES (?1, ?2, 1, unixepoch() - 120, 'transient')",
            rusqlite::params![intent.id, FIXED_1],
        )
        .unwrap();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'unknown' WHERE id = ?1",
            [&scene.candidate.work_item_id],
        )
        .unwrap();
    for _ in 0..3 {
        assert!(
            settle_with_options(
                &scene.db,
                &scene.candidate,
                &scene.executor,
                &UnconfiguredReviewer,
                true
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(
            scene
                .db
                .merge_intent_review_retry_delay_secs(&intent.id, FIXED_1)
                .unwrap(),
            None
        );
    }
}
