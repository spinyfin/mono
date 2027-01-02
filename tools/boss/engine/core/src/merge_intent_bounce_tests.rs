use super::*;
use boss_engine_merge_intent_review::{RepairReviewContext, ReviewFixContext, TransientFailure};
use boss_protocol::{
    CreateRevisionInput, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
    MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX, MergeHeadBounceReason, TaskStatus,
};
use boss_work_db::WorkDbTestCreators;

const LATER: &str = "dddd4444dddd4444dddd4444dddd4444dddd4444";
const HUMAN: &str = "eeee5555eeee5555eeee5555eeee5555eeee5555";

struct AncestryReview(MergeHeadBounceReason);

#[async_trait::async_trait]
impl RepairReview for AncestryReview {
    async fn classify_head_change(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<MergeHeadBounceReason, boss_engine_merge_intent_review::TransientFailure> {
        Ok(self.0)
    }

    async fn assess_for_ready(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &boss_engine_merge_intent_review::RepairReviewContext,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        Ok(Decision::Equivalent(
            "The automatic repair preserves the approved behavior.".into(),
        ))
    }
}

fn publish(f: &DeltaReviewScene, before: &str, after: &str) {
    let attempt =
        || {
            f.db.connect().unwrap().query_row(
        "SELECT id FROM ci_remediations WHERE head_sha_at_trigger = ?1 AND revision_task_id IS NULL LIMIT 1",
        [before], |row| row.get::<_, String>(0)).ok()
        };
    let attempt_id = attempt().unwrap_or_else(|| {
        f.complete_further_ci_repair(before, after);
        attempt().unwrap()
    });

    let revision =
        f.db.create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&f.candidate.work_item_id)
                .description("Repair required checks")
                .created_via(format!("ci-fix:{attempt_id}"))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    f.db.set_ci_remediation_revision_task_id(&attempt_id, &revision.id)
        .unwrap();
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute("UPDATE work_executions SET status = 'completed', started_at = unixepoch(), finished_at = unixepoch(), pr_head_before = ?2, pr_head_after = ?3, pr_url = ?4 WHERE id = ?1",
        rusqlite::params![execution.id, before, after, PR]).unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
    // Reproduce a publication the attempt record did not capture, while the
    // execution ledger retained the confirmed before/after SHAs.
    conn.execute("UPDATE ci_remediations SET head_sha_after = NULL", [])
        .unwrap();
    conn.execute("DELETE FROM pr_review_verdicts", []).unwrap();
}

fn publish_findings(f: &DeltaReviewScene, before: &str, after: &str) {
    let revision =
        f.db.create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&f.candidate.work_item_id)
                .description("Address review findings")
                .created_via("pr_review:prp_findings")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', started_at = unixepoch(), finished_at = unixepoch(),
                pr_head_before = ?2, pr_head_after = ?3, pr_head_baseline_absorbed = 0, pr_url = ?4
         WHERE id = ?1",
        rusqlite::params![execution.id, before, after, PR],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
}

fn options(enabled: bool) -> SettleOptions {
    SettleOptions {
        auto_review_bounce: enabled,
    }
}

fn last_deferred_reason(f: &DeltaReviewScene) -> Option<String> {
    f.db.connect()
        .unwrap()
        .query_row(
            "SELECT reason_code FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'merge_intent'
               AND json_extract(new_value, '$.event') = 'deferred'
             ORDER BY id DESC LIMIT 1",
            [&f.candidate.work_item_id],
            |row| row.get(0),
        )
        .ok()
}

#[tokio::test]
async fn merge_intent_bounce_reviews_rewrites_and_appends_then_merges_same_request() {
    for reason in [
        MergeHeadBounceReason::ReviewedCommitsRewritten,
        MergeHeadBounceReason::CommitsAppended,
    ] {
        let review = AncestryReview(reason);
        let before = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&before, APPROVED, FIXED);
        before.probe_with_prior_review(FIXED, "success");
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &before.db,
            &before.candidate,
            &before.github,
            &review,
            Some(&dispatcher),
            options(false),
        )
        .await
        .unwrap();
        assert_eq!(
            before.github.merges(),
            vec![FIXED],
            "flag off restores semantic comparison without a new review"
        );
        assert!(before.standing().unwrap().head_bounce.is_none());
        assert!(dispatcher.dispatched().is_empty());

        let f = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&f, APPROVED, FIXED);
        let original = f.standing().unwrap();
        // Stale review must not prevent the engine from admitting its replacement.
        f.db.connect()
            .unwrap()
            .execute("DELETE FROM pr_review_verdicts", [])
            .unwrap();
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        let held = f.standing().unwrap();
        assert_eq!(held.id, original.id);
        assert_eq!(held.approved_head_sha, original.approved_head_sha);
        assert_eq!(held.head_bounce.as_ref().unwrap().reason, reason);
        assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW));
        assert_eq!(dispatcher.dispatched(), vec![FIXED]);
        assert!(f.github.merges().is_empty());
        assert!(f.open_decision_chores().is_empty());
        let card = ending_card(&f);
        let status = card.merge_popover_status.unwrap();
        assert_eq!(status.next_actor.as_deref(), Some("boss"));
        assert!(status.detail.contains(&APPROVED[..8]), "{status:?}");
        assert!(status.detail.contains(&FIXED[..8]));
        assert!(!status.detail.contains("Compare commits"));
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        assert_eq!(
            dispatcher.dispatched(),
            vec![FIXED],
            "repeated probes reuse the admitted batch"
        );
        apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
        assert_eq!(f.standing().unwrap().id, original.id);
        assert_eq!(f.standing().unwrap().approved_head_sha.as_deref(), Some(FIXED));
        assert!(
            f.standing().unwrap().head_bounce.is_none(),
            "approval of the bounced head clears the bounce note"
        );
        f.observe(FIXED, "success");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        assert_eq!(f.github.merges(), vec![FIXED]);
    }
}

#[tokio::test]
async fn merge_intent_bounce_unknown_changes_require_an_explicit_decision() {
    for enabled in [false, true] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        // A later engine repair cannot account for the unknown intervening head.
        publish(&f, REVISED, FIXED);
        f.probe_with_prior_review(FIXED, "success");
        if enabled {
            // An endpoint alone must not hide the unknown intervening change.
            f.db.connect()
                .unwrap()
                .execute("UPDATE ci_remediations SET head_sha_after = ?1", [FIXED])
                .unwrap();
        }
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
            Some(&dispatcher),
            options(enabled),
        )
        .await
        .unwrap();
        assert!(f.standing().is_none());
        assert!(dispatcher.dispatched().is_empty());
        assert!(f.github.merges().is_empty());
        let card = ending_card(&f);
        if enabled {
            assert_eq!(
                card.merge_intent.unwrap().head_bounce.unwrap().reason,
                MergeHeadBounceReason::HumanOrUnknownChanges
            );
            let status = card.merge_popover_status.unwrap();
            assert_eq!(status.next_actor.as_deref(), Some("human"));
            assert!(
                status
                    .detail
                    .contains("Decide whether these changes should be included")
            );
            assert!(status.detail.contains(&APPROVED[..8]), "{status:?}");
            assert!(status.detail.contains(&FIXED[..8]));
        }
    }
}

#[test]
fn merge_intent_bounce_requires_continuous_publication_evidence_and_current_head() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    assert!(!f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap());
    publish(&f, APPROVED, REVISED);
    assert!(!f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap());
    publish(&f, REVISED, FIXED);
    assert!(f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap());
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_baseline_absorbed = 1 WHERE pr_head_after = ?1",
            [FIXED],
        )
        .unwrap();
    assert!(
        !f.db.merge_bounce_has_automatic_chain(&intent, FIXED).unwrap(),
        "an outside push during the repair is not covered by that repair"
    );
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET pr_head_baseline_absorbed = 0 WHERE pr_head_after = ?1",
            [FIXED],
        )
        .unwrap();
    let note = boss_protocol::MergeHeadBounce {
        approved_head: APPROVED.into(),
        current_head: FIXED.into(),
        reason: MergeHeadBounceReason::ReviewedCommitsRewritten,
    };
    f.observe(REVISED, "success");
    assert!(!f.db.record_merge_head_bounce(&intent.id, &note).unwrap());
    assert!(f.standing().unwrap().head_bounce.is_none());
}

#[tokio::test]
async fn merge_intent_bounce_live_kill_switch_defaults_on_and_restores_old_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    let flag = boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG;
    assert!(flags.is_enabled(flag));
    for enabled in [true, false] {
        flags.set(flag, enabled).unwrap();
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&f, APPROVED, FIXED);
        if !enabled {
            f.probe_with_prior_review(FIXED, "success");
        }
        let dispatcher = Arc::new(StubDeltaReviewDispatcher::new("base111"));
        let github = Arc::new(RecordingMergeExecutor::new());
        let host = crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)
            .with_merge_executor(github.clone())
            .with_merge_review(Arc::new(AncestryReview(
                MergeHeadBounceReason::ReviewedCommitsRewritten,
            )))
            .with_delta_review_dispatcher(dispatcher.clone())
            .with_feature_flags(flags.clone());
        host.resume_merge_after_conflict(&f.db, &NoopExecutionPublisher, &f.candidate)
            .await;
        assert!(f.standing().is_some());
        assert_eq!(
            github.merges(),
            if enabled { Vec::new() } else { vec![FIXED.to_owned()] }
        );
        assert_eq!(!dispatcher.dispatched().is_empty(), enabled);
    }
}

#[tokio::test]
async fn merge_intent_bounce_reviews_a_newer_automatic_publication_while_review_is_pending() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let original = f.standing().unwrap();
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    publish(&f, FIXED, REVISED);
    f.observe(REVISED, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(dispatcher.dispatched(), vec![FIXED, REVISED]);
    let held = f.standing().unwrap();
    assert_eq!(held.id, original.id);
    assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(held.head_bounce.unwrap().current_head, REVISED);
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn merge_intent_bounce_switch_controls_admission_retries_independently() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    reserve_review_pair(&f).await;
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let mut full_pool = StubDeltaReviewDispatcher::new("base111");
    full_pool.pool_size = 0;
    let enabled = SettleOptions {
        auto_review_bounce: true,
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&full_pool), enabled)
        .await
        .unwrap();
    assert_eq!(full_pool.dispatched(), vec![FIXED]);
    let held = f.standing().unwrap();
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW),
        "{held:?}"
    );
    assert!(held.head_bounce.is_some());
    assert!(
        f.db.review_batch_for_target(&f.candidate.work_item_id, ReviewBatchPhase::PreMerge, FIXED)
            .unwrap()
            .is_none()
    );
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), enabled)
        .await
        .unwrap();
    assert_eq!(
        dispatcher.dispatched(),
        vec![FIXED],
        "intent: {:?}; status: {:?}",
        f.standing(),
        ending_card(&f).merge_popover_status
    );
    assert!(f.github.merges().is_empty());

    let off = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&off, APPROVED, FIXED);
    reserve_review_pair(&off).await;
    settle_with_delta_options(&off.db, &off.candidate, &off.github, &review, Some(&full_pool), enabled)
        .await
        .unwrap();
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &off.db,
        &off.candidate,
        &off.github,
        &review,
        Some(&dispatcher),
        options(false),
    )
    .await
    .unwrap();
    assert!(dispatcher.dispatched().is_empty());
    assert!(off.standing().is_none());
    assert!(off.github.merges().is_empty());
}

async fn reserve_review_pair(f: &DeltaReviewScene) {
    let other =
        f.db.create_chore(
            CreateChoreInput::builder()
                .product_id(&f.candidate.product_id)
                .name("Another review")
                .autostart(false)
                .build(),
        )
        .unwrap();
    f.db.update_work_item(
        &other.id,
        WorkItemPatch {
            pr_url: Some(PR.into()),
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut dispatcher = StubDeltaReviewDispatcher::new("base111");
    dispatcher.pool_size = 0;
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&f.db, &other.id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::Created { .. }
    ));
}

struct FailingClassify;

#[async_trait::async_trait]
impl RepairReview for FailingClassify {
    async fn classify_head_change(&self, _: &str, _: &str, _: &str) -> Result<MergeHeadBounceReason, TransientFailure> {
        Err(TransientFailure("compare 404: approved commit is gone".into()))
    }

    async fn assess_for_ready(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &boss_engine_merge_intent_review::RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        Ok(Decision::Equivalent(
            "The automatic repair preserves the approved behavior.".into(),
        ))
    }
}

#[tokio::test]
async fn merge_intent_bounce_waits_when_the_card_is_blocked_or_ci_is_red() {
    for (status, blocked_reason, ci_state) in [
        (TaskStatus::Blocked, Some("ci_failure"), "success"),
        (TaskStatus::InReview, None, "failure"),
    ] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        publish(&f, APPROVED, FIXED);
        f.db.update_work_item(
            &f.candidate.work_item_id,
            WorkItemPatch {
                status: Some(status.as_str().into()),
                blocked_reason: blocked_reason.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap();
        f.observe(FIXED, ci_state);
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        assert!(dispatcher.dispatched().is_empty(), "{status:?} {ci_state}");
        assert!(f.standing().is_some());
        assert!(f.standing().unwrap().head_bounce.is_none());
        assert!(f.github.merges().is_empty());
    }
}

#[tokio::test]
async fn merge_intent_bounce_does_not_remint_a_completed_full_pair_review() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&f.db, &f.candidate.work_item_id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::Created { .. }
    ));
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(dispatcher.dispatched(), vec![FIXED]);
    let generation: i64 =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT generation FROM pr_review_batches
             WHERE cycle_root_id = ?1 AND phase = 'pre_merge' AND target_sha = ?2
             ORDER BY generation DESC LIMIT 1",
                rusqlite::params![f.candidate.work_item_id, FIXED],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(generation, 1);
    assert!(f.standing().is_some());
    f.observe(FIXED, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(f.github.merges(), vec![FIXED]);
}

#[tokio::test]
async fn merge_intent_bounce_completed_full_pair_wakeup_enqueues_in_single_pass() {
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);

    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&f.db, &f.candidate.work_item_id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::Created { .. }
    ));
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        f.github.merges(),
        vec![FIXED],
        "the completed full-pair review is reused and enqueued in one pass"
    );
}

#[tokio::test]
async fn merge_intent_bounce_keeps_findings_revisions_and_later_ci_repairs() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    publish_findings(&f, FIXED, REVISED);
    f.observe(REVISED, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(
        f.standing().is_some(),
        "a findings revision must not end the merge request as unknown changes"
    );
    assert_eq!(
        dispatcher.dispatched(),
        vec![FIXED, REVISED],
        "a findings revision is an automatic publication and must re-review the current head"
    );
    assert_eq!(
        f.standing().unwrap().head_bounce.as_ref().unwrap().current_head,
        REVISED
    );
    publish(&f, REVISED, LATER);
    f.observe(LATER, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(f.standing().is_some());
    assert!(
        dispatcher.dispatched().contains(&LATER.to_owned()),
        "a later CI repair on top of a findings revision is an automatic chain: {:?}",
        dispatcher.dispatched()
    );
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn merge_intent_bounce_clears_on_approval_and_ignores_stale_note_when_switch_is_off() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
    assert!(f.standing().unwrap().head_bounce.is_none());
    publish(&f, FIXED, REVISED);
    f.probe_with_prior_review(REVISED, "success");
    let off = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&off), options(false))
        .await
        .unwrap();
    assert!(off.dispatched().is_empty());
    assert_eq!(f.github.merges(), vec![REVISED]);
}

#[tokio::test]
async fn merge_intent_bounce_ends_a_human_push_while_bounce_review_is_pending() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    f.observe(HUMAN, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(f.standing().is_none());
    let card = ending_card(&f);
    let ended = card.merge_intent.as_ref().unwrap();
    let bounce = ended.head_bounce.as_ref().unwrap();
    assert_eq!(bounce.reason, MergeHeadBounceReason::HumanOrUnknownChanges);
    assert_eq!(bounce.current_head, HUMAN);
    let detail = ended.detail.as_deref().unwrap();
    assert!(detail.contains(&APPROVED[..8]), "{detail}");
    assert!(detail.contains(&HUMAN[..8]), "{detail}");
    assert!(
        detail.contains("Decide whether these changes should be included"),
        "{detail}"
    );
}

#[tokio::test]
async fn merge_intent_bounce_backs_off_classify_failures_then_reviews_the_current_head() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &FailingClassify,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(f.standing().is_some());
    assert!(dispatcher.dispatched().is_empty());
    assert!(f.github.merges().is_empty());
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts
             SET attempts = 4, last_attempt = unixepoch() - 1000
             WHERE error_class = 'head_bounce_classify'",
            [],
        )
        .unwrap();
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &FailingClassify,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(f.standing().is_some());
    assert_eq!(dispatcher.dispatched(), vec![FIXED]);
    assert!(f.github.merges().is_empty());
    let bounce = f.standing().unwrap().head_bounce.unwrap();
    assert_eq!(bounce.reason, MergeHeadBounceReason::AutomaticFixesChangedReviewedHead);
    let status = ending_card(&f).merge_popover_status.unwrap();
    assert_eq!(status.next_actor.as_deref(), Some("boss"));
    assert!(
        status.detail.contains("Automatic fixes changed the reviewed head"),
        "{status:?}"
    );
    assert!(status.detail.contains(&APPROVED[..8]), "{status:?}");
    assert!(status.detail.contains(&FIXED[..8]), "{status:?}");
}

#[tokio::test]
async fn merge_intent_bounce_does_not_rewrite_an_unchanged_note_on_backoff() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);
    let mut full_pool = StubDeltaReviewDispatcher::new("base111");
    full_pool.pool_size = 0;
    reserve_review_pair(&f).await;
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&full_pool), options(true))
        .await
        .unwrap();
    let first = f.standing().unwrap().head_bounce.clone();
    assert!(first.is_some());
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&full_pool), options(true))
        .await
        .unwrap();
    assert_eq!(f.standing().unwrap().head_bounce, first);
}

#[tokio::test]
async fn merge_intent_records_not_ready_wait_when_bounce_cannot_apply() {
    for enabled in [false, true] {
        for (blocked_reason, mergeable, active_ci, expected) in [
            ("merge_conflict", "dirty", false, "waiting_for_conflict_resolution"),
            ("ci_failure", "mergeable", true, "waiting_for_ci_fix"),
        ] {
            let f = DeltaReviewScene::new(APPROVED, FIXED);
            if active_ci {
                let conn = f.db.connect().unwrap();
                conn.execute(
                    "UPDATE ci_remediations SET status = 'running', head_sha_after = NULL",
                    [],
                )
                .unwrap();
            }
            f.db.update_work_item(
                &f.candidate.work_item_id,
                WorkItemPatch {
                    status: Some(TaskStatus::Blocked.as_str().into()),
                    blocked_reason: Some(blocked_reason.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            f.db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET pr_mergeable_state = ?2 WHERE id = ?1",
                    rusqlite::params![f.candidate.work_item_id, mergeable],
                )
                .unwrap();
            let dispatcher = StubDeltaReviewDispatcher::new("base111");
            settle_with_delta_options(
                &f.db,
                &f.candidate,
                &f.github,
                &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
                Some(&dispatcher),
                options(enabled),
            )
            .await
            .unwrap();
            assert_eq!(
                last_deferred_reason(&f).as_deref(),
                Some(expected),
                "enabled={enabled} blocked_reason={blocked_reason}"
            );
            assert!(dispatcher.dispatched().is_empty(), "enabled={enabled} {blocked_reason}");
            assert!(f.standing().is_some(), "enabled={enabled} {blocked_reason}");
        }

        // Unchanged head on a non-ready InReview card also keeps the original
        // not-ready wait reason even when bounce is enabled.
        let unchanged = DeltaReviewScene::new(APPROVED, APPROVED);
        unchanged
            .db
            .connect()
            .unwrap()
            .execute("DELETE FROM pr_review_verdicts", [])
            .unwrap();
        unchanged.observe(APPROVED, "success");
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &unchanged.db,
            &unchanged.candidate,
            &unchanged.github,
            &AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten),
            Some(&dispatcher),
            options(enabled),
        )
        .await
        .unwrap();
        assert_eq!(
            last_deferred_reason(&unchanged).as_deref(),
            Some("waiting_for_review"),
            "enabled={enabled} unchanged head"
        );
        assert!(dispatcher.dispatched().is_empty());
        assert!(unchanged.standing().is_some());
    }
}

struct BounceDecisionReview {
    reason: MergeHeadBounceReason,
    repair_decision: Decision,
    review_fix_decision: Decision,
    review_fix_calls: AtomicUsize,
}

impl BounceDecisionReview {
    fn repair(reason: MergeHeadBounceReason, decision: Decision) -> Self {
        Self {
            reason,
            repair_decision: decision.clone(),
            review_fix_decision: decision,
            review_fix_calls: AtomicUsize::new(0),
        }
    }

    fn review_fix(reason: MergeHeadBounceReason, decision: Decision) -> Self {
        Self {
            reason,
            repair_decision: Decision::Equivalent("repair equivalent".into()),
            review_fix_decision: decision,
            review_fix_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl RepairReview for BounceDecisionReview {
    async fn classify_head_change(&self, _: &str, _: &str, _: &str) -> Result<MergeHeadBounceReason, TransientFailure> {
        Ok(self.reason)
    }

    async fn assess_for_ready(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        Ok(self.repair_decision.clone())
    }

    async fn assess_review_fix(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &ReviewFixContext,
    ) -> Result<Decision, TransientFailure> {
        self.review_fix_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.review_fix_decision.clone())
    }
}

fn publish_held_review_fix(f: &DeltaReviewScene, before: &str, after: &str) {
    let revision =
        f.db.create_review_finding_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&f.candidate.work_item_id)
                .name("PR #4652 review: 1 finding(s)")
                .description("### [medium] Clarify wording\n**File:** `src/lib.rs`  \n\nClarify wording.\n")
                .created_via("pr_review:prp_held_findings")
                .autostart(false)
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', started_at = unixepoch(), finished_at = unixepoch(),
                pr_head_before = ?2, pr_head_after = ?3, pr_head_baseline_absorbed = 0, pr_url = ?4
         WHERE id = ?1",
        rusqlite::params![execution.id, before, after, PR],
    )
    .unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
        .unwrap();
    let _ = f.db.complete_merge_disarm(&f.candidate.work_item_id, PR);
}

#[tokio::test]
async fn merge_intent_bounce_runs_significance_gate_for_waiting_review_fix() {
    // Minor review fix passes the significance gate and then queues a full pair review.
    let minor = DeltaReviewScene::new(APPROVED, FIXED);
    minor
        .db
        .connect()
        .unwrap()
        .execute("DELETE FROM ci_remediations", [])
        .unwrap();
    publish_held_review_fix(&minor, APPROVED, FIXED);
    assert_eq!(
        minor.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
    );
    minor
        .db
        .connect()
        .unwrap()
        .execute("DELETE FROM pr_review_verdicts", [])
        .unwrap();
    minor.observe(FIXED, "success");
    let minor_review = BounceDecisionReview::review_fix(
        MergeHeadBounceReason::CommitsAppended,
        Decision::Equivalent("minor wording tweak".into()),
    );
    let minor_dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &minor.db,
        &minor.candidate,
        &minor.github,
        &minor_review,
        Some(&minor_dispatcher),
        SettleOptions {
            auto_review_bounce: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(minor_review.review_fix_calls.load(Ordering::SeqCst), 1);
    assert_eq!(minor_dispatcher.dispatched(), vec![FIXED]);
    let held = minor.standing().unwrap();
    assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW));
    assert_eq!(
        held.head_bounce.as_ref().unwrap().reason,
        MergeHeadBounceReason::CommitsAppended
    );

    // Significant review fix fails the significance gate and holds the standing
    // intent for an owner decision without dispatching a reviewer pair.
    let significant = DeltaReviewScene::new(APPROVED, FIXED);
    significant
        .db
        .connect()
        .unwrap()
        .execute("DELETE FROM ci_remediations", [])
        .unwrap();
    publish_held_review_fix(&significant, APPROVED, FIXED);
    assert_eq!(
        significant.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
    );
    significant
        .db
        .connect()
        .unwrap()
        .execute("DELETE FROM pr_review_verdicts", [])
        .unwrap();
    significant.observe(FIXED, "success");
    let sig_review = BounceDecisionReview::review_fix(
        MergeHeadBounceReason::CommitsAppended,
        Decision::NeedsReview("changed public API behavior".into()),
    );
    let sig_dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &significant.db,
        &significant.candidate,
        &significant.github,
        &sig_review,
        Some(&sig_dispatcher),
        SettleOptions {
            auto_review_bounce: true,
        },
    )
    .await
    .unwrap();
    assert_eq!(sig_review.review_fix_calls.load(Ordering::SeqCst), 1);
    assert!(sig_dispatcher.dispatched().is_empty());
    let held = significant.standing().unwrap();
    assert_eq!(held.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert_eq!(significant.open_decision_chores().len(), 1);
    assert!(significant.github.merges().is_empty());
}

#[tokio::test]
async fn merge_intent_bounce_repair_return_to_ready_with_durable_chain() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let note = ended_note(boss_protocol::MergeRequestEndReason::OutsideScope, 1);
    let review = BounceDecisionReview::repair(
        MergeHeadBounceReason::ReviewedCommitsRewritten,
        Decision::NeedsOwnerJudgement(OwnerJudgementEscalation {
            reason: note.detail.clone(),
            detail: note.detail.clone(),
            review: None,
            ending: Some(Box::new(note.clone())),
        }),
    );
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
        },
    )
    .await
    .unwrap();
    assert!(f.standing().is_none());
    assert!(f.open_decision_chores().is_empty());
    assert!(dispatcher.dispatched().is_empty());
    assert!(f.github.merges().is_empty());
    let card = ending_card(&f);
    let intent = card.merge_intent.as_ref().unwrap();
    assert_eq!(intent.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        intent.head_bounce.as_ref().unwrap().reason,
        MergeHeadBounceReason::ReviewedCommitsRewritten
    );
    assert_eq!(card.merge_popover_status.unwrap().ended_request, Some(note));
}

#[tokio::test]
async fn merge_intent_bounce_dispatch_errors_exhaust_with_durable_chain() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let review = AncestryReview(MergeHeadBounceReason::CommitsAppended);
    let dispatcher = UnavailableDispatcher {
        calls: AtomicUsize::new(0),
        defer: false,
    };
    for attempt in 1..=3 {
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        assert_eq!(dispatcher.calls.load(Ordering::SeqCst), attempt);
        assert!(
            settle_with_delta_options(
                &f.db,
                &f.candidate,
                &f.github,
                &review,
                Some(&dispatcher),
                options(true)
            )
            .await
            .unwrap()
            .is_none()
        );
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000",
                [],
            )
            .unwrap();
    }
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(dispatcher.calls.load(Ordering::SeqCst), 3);
    let held = f.standing().unwrap();
    assert_eq!(
        held.head_bounce.as_ref().unwrap().reason,
        MergeHeadBounceReason::CommitsAppended
    );
    assert!(held.detail.unwrap().contains("PR metadata unavailable"));
    assert!(f.open_decision_chores().is_empty());
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn merge_intent_bounce_failed_batches_exhaust_with_durable_chain() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    publish(&f, APPROVED, FIXED);
    let review = AncestryReview(MergeHeadBounceReason::CommitsAppended);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    for _ in 0..3 {
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            options(true),
        )
        .await
        .unwrap();
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE kind = 'pr_review'",
            [],
        )
        .unwrap();
        conn.execute("UPDATE pr_review_batches SET status = 'failed'", [])
            .unwrap();
        conn.execute(
            "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000",
            [],
        )
        .unwrap();
    }
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(dispatcher.dispatched().len(), 3);
    let held = f.standing().unwrap();
    assert_eq!(
        held.head_bounce.as_ref().unwrap().reason,
        MergeHeadBounceReason::CommitsAppended
    );
    assert!(held.detail.unwrap().contains("failed after 3 batches"));
    assert!(f.open_decision_chores().is_empty());
    assert!(f.github.merges().is_empty());
}

fn publish_failed_repair(f: &DeltaReviewScene, before: &str, after: &str, verified_push: bool) -> String {
    publish(f, before, after);
    let conn = f.db.connect().unwrap();
    let (execution_id, revision_id): (String, String) = conn
        .query_row(
            "SELECT e.id, e.work_item_id FROM work_executions e
             JOIN tasks t ON t.id = e.work_item_id
             WHERE t.parent_task_id = ?1 AND e.kind = 'revision_implementation'
             ORDER BY e.rowid DESC LIMIT 1",
            [&f.candidate.work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(conn);
    if verified_push {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        f.db.record_verified_execution_ref_update(&execution_id, PR, before, after)
            .unwrap()
            .expect("verified push recorded");
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE execution_verified_pushes SET recorded_at = ?2 WHERE execution_id = ?1",
                rusqlite::params![&execution_id, now + 1],
            )
            .unwrap();
    }
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'failed', last_error = 'failed after push' WHERE id = ?1",
        [&execution_id],
    )
    .unwrap();
    // Close the moot repair revision the way `retire_settled_remediation_attempts_for_clean_head`
    // does on `settle_after_clean_probe_with_remediation_review`.
    conn.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&revision_id])
        .unwrap();
    execution_id
}

#[tokio::test]
async fn merge_intent_bounce_continues_failed_repair_with_verified_push_and_gates_on_review_and_switch() {
    let review = AncestryReview(MergeHeadBounceReason::ReviewedCommitsRewritten);

    // 1. Proven push on a failed repair run + green CI + clean pair AI review -> merges FIXED.
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let original = f.standing().unwrap();
    publish_failed_repair(&f, APPROVED, FIXED, true);
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert_eq!(dispatcher.dispatched(), vec![FIXED]);
    assert!(f.github.merges().is_empty(), "must wait for AI review before merging");

    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
    assert_eq!(f.standing().unwrap().id, original.id);
    assert_eq!(f.standing().unwrap().approved_head_sha.as_deref(), Some(FIXED));
    f.observe(FIXED, "success");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert_eq!(f.github.merges(), vec![FIXED]);

    // 2. Proven push on a failed repair run + review findings -> does not merge.
    let with_findings = DeltaReviewScene::new(APPROVED, FIXED);
    publish_failed_repair(&with_findings, APPROVED, FIXED, true);
    let findings_dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &with_findings.db,
        &with_findings.candidate,
        &with_findings.github,
        &review,
        Some(&findings_dispatcher),
        options(true),
    )
    .await
    .unwrap();
    apply_batch_verdict(
        &with_findings.db,
        &with_findings.candidate.work_item_id,
        PR,
        FIXED,
        true,
    );
    with_findings.observe(FIXED, "success");
    settle_with_delta_options(
        &with_findings.db,
        &with_findings.candidate,
        &with_findings.github,
        &review,
        Some(&findings_dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(with_findings.github.merges().is_empty());

    // 3. Failed repair run without proven push -> ends as HumanOrUnknownChanges and logs run_id & status.
    let log = boss_work_db::test_support::TraceLog::default();
    let _guard = log.install();
    let unproven = DeltaReviewScene::new(APPROVED, FIXED);
    let failed_exec_id = publish_failed_repair(&unproven, APPROVED, FIXED, false);
    unproven.probe_with_prior_review(FIXED, "success");
    let unproven_dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &unproven.db,
        &unproven.candidate,
        &unproven.github,
        &review,
        Some(&unproven_dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(unproven.standing().is_none());
    assert!(unproven.github.merges().is_empty());
    assert!(log.has(&[
        "merge intent: no automatic fix accounts for the PR head",
        &failed_exec_id,
        "failed",
        "run_not_completed",
    ]));

    // 4. Kill switch off restores refusal even with a proven push.
    let switched_off = DeltaReviewScene::new(APPROVED, FIXED);
    publish_failed_repair(&switched_off, APPROVED, FIXED, true);
    switched_off
        .db
        .set_merge_intent_failed_repair_push_evidence(false)
        .unwrap();
    switched_off.probe_with_prior_review(FIXED, "success");
    let off_dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &switched_off.db,
        &switched_off.candidate,
        &switched_off.github,
        &review,
        Some(&off_dispatcher),
        options(true),
    )
    .await
    .unwrap();
    assert!(switched_off.standing().is_none());
    assert!(switched_off.github.merges().is_empty());
}
