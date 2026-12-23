use super::*;
use boss_protocol::{
    MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_CI_FIX_DECLINED, MERGE_INTENT_REASON_OWNER_DECLINED, ProposalKind,
    ProposalState, QueueCiEvidence, QueueCiRun, RunDoneOutcome, RunDoneProposalPayload,
};

const PR: &str = "https://github.com/example/repo/pull/42";

struct Fixture {
    db: WorkDb,
    product: String,
    task: String,
}

/// A chore in review on [`PR`] whose last probed head is `head-1`.
fn fixture() -> Fixture {
    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Merge intent");
    let task = crate::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-1' WHERE id = ?1", [&task.id])
        .unwrap();
    Fixture {
        db,
        product: product.id,
        task: task.id,
    }
}

impl Fixture {
    fn request(&self) -> MergeIntent {
        let intent = self.db.record_merge_intent(&self.task, PR, Some("head-1")).unwrap();
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2 WHERE id = ?1",
                [&intent.id],
            )
            .unwrap();
        self.stored(&intent.id)
    }

    fn stored(&self, id: &str) -> MergeIntent {
        query_intent(&self.db.connect().unwrap(), "id = ?1", [id])
            .unwrap()
            .unwrap()
    }

    /// What the board would put on the card.
    fn on_card(&self) -> Option<MergeIntent> {
        self.db
            .get_work_tree(&self.product)
            .unwrap()
            .chores
            .into_iter()
            .find(|task| task.id == self.task)
            .unwrap()
            .merge_intent
    }

    fn patch(&self, patch: WorkItemPatch) {
        self.db.update_work_item(&self.task, patch).unwrap();
    }

    fn revision(&self, created_via: &str) {
        self.db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.task)
                    .description(format!("Follow-up from {created_via}"))
                    .created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
    }
}

#[test]
fn a_request_is_recorded_against_the_approved_head_and_shown_on_the_card() {
    let f = fixture();
    assert!(f.on_card().is_none(), "no request, nothing on the card");
    let intent = f.request();
    assert!(intent.is_active());
    assert_eq!(intent.approved_head_sha.as_deref(), Some("head-1"));
    assert_eq!(f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().id, intent.id);
    assert_eq!(f.on_card().unwrap().id, intent.id);
    let single = match f.db.get_work_item(&f.task).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("expected a chore, got {other:?}"),
    };
    assert_eq!(single.merge_intent.unwrap().id, intent.id, "single-item reads agree");
}

#[test]
fn a_request_without_a_head_uses_the_last_probed_head() {
    let f = fixture();
    let intent = f.db.record_merge_intent(&f.task, PR, None).unwrap();
    assert_eq!(intent.approved_head_sha.as_deref(), Some("head-1"));
}

#[test]
fn asking_again_supersedes_the_standing_request() {
    let f = fixture();
    let first = f.request();
    let second = f.db.record_merge_intent(&f.task, PR, Some("head-2")).unwrap();
    assert_eq!(f.stored(&first.id).status, MERGE_INTENT_SUPERSEDED);
    assert_eq!(f.on_card().unwrap().id, second.id);
    assert_eq!(f.on_card().unwrap().approved_head_sha.as_deref(), Some("head-2"));
}

#[test]
fn a_failed_merge_attempt_and_its_automatic_fix_leave_the_request_standing() {
    let f = fixture();
    let intent = f.request();
    // The submission is retired when the PR leaves the queue.
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.task)
            .pr_url(PR)
            .head_sha("head-1")
            .build(),
        "{}",
    )
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE github_merge_intents SET created_at = '100'", [])
        .unwrap();
    f.db.retire_github_merge_intent_on_dequeue(&f.task, PR, "head-1", 200)
        .unwrap()
        .unwrap();
    assert_eq!(
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "FAILED_CHECKS",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None
        )
        .unwrap(),
        MergeQueueDeparture::Standing
    );
    // CI remediation blocks the card, spawns its revision and unblocks it.
    f.db.mark_chore_blocked_ci_failure(&f.task, PR, None).unwrap();
    assert_eq!(
        f.db.task_blocked_reason(&f.task).unwrap().as_deref(),
        Some("ci_failure")
    );
    f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
    f.db.clear_chore_blocked_ci_failure(&f.task, PR).unwrap();
    // So does a conflict against the base.
    f.db.mark_chore_blocked_merge_conflict(&f.task, PR).unwrap();
    assert_eq!(
        f.db.task_blocked_reason(&f.task).unwrap().as_deref(),
        Some("merge_conflict")
    );
    f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt-2"));
    f.db.clear_chore_blocked_merge_conflict(&f.task, PR).unwrap();
    assert_eq!(f.db.task_blocked_reason(&f.task).unwrap(), None);
    assert!(f.stored(&intent.id).is_active());
    assert_eq!(f.on_card().unwrap().id, intent.id);
    // Exhaustion ends the merge request, unlike a repair still in progress.
    f.db.mark_chore_blocked_ci_failure_exhausted(&f.task, PR).unwrap();
    assert_eq!(
        f.db.task_blocked_reason(&f.task).unwrap().as_deref(),
        Some("ci_failure_exhausted")
    );
    f.db.clear_chore_blocked_ci_failure(&f.task, PR).unwrap();
    assert_eq!(f.stored(&intent.id).status, MERGE_INTENT_NEEDS_REVIEW);
    assert!(
        f.on_card()
            .unwrap()
            .detail
            .unwrap()
            .contains("required checks still fail")
    );
}

#[test]
fn a_fix_is_owed_from_a_failed_checks_departure_until_one_is_started() {
    let f = fixture();
    let intent = f.request();
    assert_eq!(
        f.db.merge_intent_remediation(&intent).unwrap(),
        MergeIntentRemediation::default()
    );
    f.db.note_merge_intent_left_queue_at_head(
        &f.task,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
    .unwrap();
    assert!(f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
    // The rebounce pass mints the attempt, as `ci_watch` does.
    f.db.insert_ci_remediation(
        CiRemediationInsertInput::builder()
            .product_id(&f.product)
            .work_item_id(&f.task)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .head_sha_at_trigger("mq:head-1")
            .attempt_kind("fix")
            .consumes_budget(1)
            .failed_checks("[]")
            .failure_kind("merge_queue_rebounce")
            .before_commit_sha("queue-commit")
            .build(),
    )
    .unwrap()
    .unwrap();
    let remediation = f.db.merge_intent_remediation(&intent).unwrap();
    assert!(!remediation.fix_owed, "the fix that was owed has been started");
    assert_eq!(remediation.ci_fixes, 1);
    assert_eq!(remediation.conflict_resolutions, 0);
}

#[test]
fn a_declined_fix_ends_the_request_when_automatic_maintenance_is_off() {
    let f = fixture();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE products SET auto_pr_maintenance_enabled = 0 WHERE id = ?1",
            [&f.product],
        )
        .unwrap();
    let intent = f.request();
    assert_eq!(
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "failed_checks",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None
        )
        .unwrap(),
        MergeQueueDeparture::Standing
    );
    assert!(
        f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::MaintenanceDisabled)
            .unwrap()
    );
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_CI_FIX_DECLINED));
    assert!(
        ended.detail.unwrap().contains("automatic PR maintenance is off"),
        "the card says why the merge will not be retried"
    );
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());
}

#[test]
fn a_declined_fix_ends_the_request_when_the_ci_fix_budget_is_spent() {
    let f = fixture();
    f.db.set_ci_attempt_budget(&f.task, Some(0)).unwrap();
    let intent = f.request();
    assert_eq!(
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "failed_checks",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None
        )
        .unwrap(),
        MergeQueueDeparture::Standing
    );
    assert!(
        f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::BudgetExhausted)
            .unwrap()
    );
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        ended.reason.as_deref(),
        Some(boss_protocol::MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED)
    );
    assert!(ended.is_queue_ci_budget_exhausted());
    assert!(
        ended
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("CI-fix budget is spent"))
    );
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());
}

#[test]
fn a_declined_fix_ends_the_request_when_the_same_head_already_had_a_ci_fix() {
    let f = fixture();
    f.request();
    f.db.insert_ci_remediation(
        CiRemediationInsertInput::builder()
            .product_id(&f.product)
            .work_item_id(&f.task)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .head_sha_at_trigger("mq:head-1")
            .attempt_kind("fix")
            .consumes_budget(1)
            .failed_checks("[]")
            .failure_kind("merge_queue_rebounce")
            .before_commit_sha("queue-commit")
            .build(),
    )
    .unwrap()
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE ci_remediations SET created_at = '1'", [])
        .unwrap();
    // A new merge request of the same head, then the queue rejects it
    // again. Rebounce will not mint a second attempt for this episode.
    let second = f.request();
    assert_eq!(
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "failed_checks",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None
        )
        .unwrap(),
        MergeQueueDeparture::Standing
    );
    assert!(
        f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::EpisodeAlreadyHandled)
            .unwrap()
    );
    let ended = f.stored(&second.id);
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert!(ended.detail.unwrap().contains("already had a CI fix"));
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());
}

#[test]
fn a_repeated_decline_after_the_fix_was_minted_leaves_the_request_standing() {
    let f = fixture();
    let intent = f.request();
    let event_time = boss_engine_utils::epoch_time::now_epoch_secs() - 1;
    // Rebounce mints the attempt for this dequeue.
    f.db.insert_ci_remediation(
        CiRemediationInsertInput::builder()
            .product_id(&f.product)
            .work_item_id(&f.task)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .head_sha_at_trigger("mq:head-1")
            .attempt_kind("fix")
            .consumes_budget(1)
            .failed_checks("[]")
            .failure_kind("merge_queue_rebounce")
            .before_commit_sha("queue-commit")
            .build(),
    )
    .unwrap()
    .unwrap();
    // Observation lagged the mint: use the event time, not the later sweep time.
    f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "failed_checks", event_time, None)
        .unwrap();
    let stamp: String =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT fix_owed_since FROM merge_intents WHERE id = ?1",
                [&intent.id],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(stamp, event_time.to_string());
    // The next sweep sees the same episode, finds it handled, and says so.
    assert!(
        !f.db
            .decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::EpisodeAlreadyHandled)
            .unwrap()
    );
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_some());
    assert!(!f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
}

#[test]
fn an_older_same_head_attempt_counts_as_handling_an_owed_fix() {
    let f = fixture();
    let intent = f.request();
    f.db.note_merge_intent_left_queue_at_head(
        &f.task,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
    .unwrap();
    assert!(f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
    let attempt =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger("mq:head-1")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha("queue-commit")
                .build(),
        )
        .unwrap()
        .unwrap();
    // Clock skew / a row minted before the dequeue stamp still counts.
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET created_at = '1' WHERE id = ?1",
            [&attempt.id],
        )
        .unwrap();
    let remediation = f.db.merge_intent_remediation(&intent).unwrap();
    assert!(!remediation.fix_owed, "the same-head episode is already handled");
}

#[test]
fn declining_an_owed_fix_from_the_rebounce_path_ends_the_request() {
    let f = fixture();
    let intent = f.request();
    f.db.note_merge_intent_left_queue_at_head(
        &f.task,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
    .unwrap();
    assert!(f.db.merge_intent_remediation(&intent).unwrap().fix_owed);
    assert!(
        f.db.decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::Suppressed)
            .unwrap()
    );
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
    assert!(ended.detail.unwrap().contains("suppressed"));
    assert!(
        !f.db
            .decline_owed_merge_intent_ci_fix(&f.task, PR, MergeIntentCiFixDecline::Suppressed)
            .unwrap(),
        "already ended"
    );
}

#[test]
fn an_ended_request_stays_on_the_card_through_later_revisions_and_head_moves() {
    let ended = |f: &Fixture| {
        let intent = f.request();
        f.db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_CI_FIX_DECLINED,
                detail: Some("Review before merging again: an automatic CI fix changed the PR.".into()),
                decided_head_sha: Some("head-1".into()),
            },
        )
        .unwrap();
        intent
    };
    // Every kind of later revision, automatic fix or not: the request is
    // still gone and the person still has to ask again.
    for created_via in [
        format!("{CREATED_VIA_CI_FIX_PREFIX}later"),
        format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}later"),
        "pr_review:exec_9".to_owned(),
        "operator".to_owned(),
    ] {
        let f = fixture();
        let intent = ended(&f);
        f.revision(&created_via);
        let shown = f.on_card().expect("the card still says why the request ended");
        assert_eq!(shown.id, intent.id, "{created_via}");
        assert_eq!(
            shown.status, MERGE_INTENT_NEEDS_REVIEW,
            "an ended request is not ended twice"
        );
        assert!(shown.detail.unwrap().contains("an automatic CI fix changed the PR"));
    }

    let f = fixture();
    let intent = ended(&f);
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1", [&f.task])
        .unwrap();
    assert_eq!(
        f.on_card().unwrap().id,
        intent.id,
        "nor does a moved PR head take it off"
    );

    // Asking again is what replaces it.
    let again = f.request();
    assert_eq!(f.on_card().unwrap().id, again.id);
}

#[test]
fn leaving_the_queue_for_a_reason_the_engine_does_not_fix_ends_the_request() {
    for reason in ["manual_removal", "queue_cleared", "something_new"] {
        let f = fixture();
        let intent = f.request();
        assert_eq!(
            f.db.note_merge_intent_left_queue_at_head(
                &f.task,
                PR,
                reason,
                boss_engine_utils::epoch_time::now_epoch_secs(),
                None
            )
            .unwrap(),
            MergeQueueDeparture::Ended,
            "{reason}"
        );
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_LAPSED);
        assert_eq!(
            ended.reason.as_deref(),
            Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
        );
        assert!(ended.detail.unwrap().contains(reason));
        assert_eq!(f.on_card().unwrap().id, intent.id, "the card says why");
    }
    let f = fixture();
    f.request();
    assert_eq!(
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            PR,
            "merge_conflict",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None
        )
        .unwrap(),
        MergeQueueDeparture::Standing
    );
    assert_eq!(
        f.db.note_merge_intent_left_queue_at_head(
            &f.task,
            "https://github.com/example/repo/pull/7",
            "manual_removal",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None
        )
        .unwrap(),
        MergeQueueDeparture::NoIntent
    );
}

#[test]
fn dequeue_replays_cannot_replace_a_newer_obligation_or_request() {
    let f = fixture();
    let intent = f.request();
    f.db.connect()
        .unwrap()
        .execute("UPDATE merge_intents SET created_at = '10'", [])
        .unwrap();
    for time in [20, 20, 19, 10, 9] {
        f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "failed_checks", time, None)
            .unwrap();
    }
    let stamp: String =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT fix_owed_since FROM merge_intents WHERE id = ?1",
                [&intent.id],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(stamp, "20");
    f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "manual_removal", 19, None)
        .unwrap();
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_some());
    let replacement = f.request();
    f.db.note_merge_intent_left_queue_at_head(&f.task, PR, "manual_removal", 20, None)
        .unwrap();
    assert_eq!(
        f.db.active_merge_intent(&f.task, PR).unwrap().unwrap().id,
        replacement.id
    );
}

#[test]
fn upgrading_revision_triggers_keeps_the_new_ending_on_the_card() {
    let f = fixture();
    let intent = f.request();
    let conn = f.db.connect().unwrap();
    // Recreate the shipped trigger pair, then apply the new migration.
    migrate(&conn).unwrap();
    migrate_dequeue_tracking(&conn).unwrap();
    let clear_triggers: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'merge_intents_clear_ended_on_revision'",
        [], |row| row.get(0)
    ).unwrap();
    assert_eq!(clear_triggers, 0);
    drop(conn);
    f.revision("operator");
    assert_eq!(f.on_card().unwrap().id, intent.id);
    assert_eq!(f.stored(&intent.id).status, MERGE_INTENT_INVALIDATED);
}

#[test]
fn a_revision_that_is_not_an_automatic_fix_ends_the_request() {
    for created_via in [
        "pr_review:exec_1",
        "cli",
        "operator",
        "guide-comment:series_1",
        "progression:exec_2",
    ] {
        let f = fixture();
        let intent = f.request();
        f.revision(created_via);
        let ended = f.stored(&intent.id);
        assert_eq!(ended.status, MERGE_INTENT_INVALIDATED, "{created_via}");
        assert_eq!(
            ended.reason.as_deref(),
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
        );
        assert_eq!(f.on_card().unwrap().id, intent.id, "the card says why");
        let sentence = ended.detail.unwrap();
        assert_eq!(
            sentence.contains("the automatic review asked for changes"),
            created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX),
            "{created_via}: {sentence}"
        );
        assert!(sentence.ends_with("Review the result, then merge again."), "{sentence}");
    }
}

#[test]
fn moving_the_card_or_rebinding_its_pr_withdraws_the_request() {
    let f = fixture();
    let intent = f.request();
    f.patch(WorkItemPatch {
        status: Some("active".into()),
        ..Default::default()
    });
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_WITHDRAWN);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_MOVED_OUT_OF_REVIEW));
    f.patch(WorkItemPatch {
        status: Some("in_review".into()),
        ..Default::default()
    });
    assert!(f.on_card().is_none(), "returning to review does not bring it back");
    assert!(f.db.active_merge_intent(&f.task, PR).unwrap().is_none());

    let intent = f.request();
    f.patch(WorkItemPatch {
        pr_url: Some("https://github.com/example/repo/pull/43".into()),
        ..Default::default()
    });
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_WITHDRAWN);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_PR_REBOUND));
    assert!(f.on_card().is_none());
}

#[test]
fn parking_ends_the_request_for_the_item_and_for_a_parked_project() {
    let f = fixture();
    let intent = f.request();
    f.db.park_work_item_as_actor(&f.task, true, Some("later"), "human")
        .unwrap();
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_PARKED));
    f.db.park_work_item_as_actor(&f.task, false, None, "human").unwrap();
    assert!(
        f.db.active_merge_intent(&f.task, PR).unwrap().is_none(),
        "un-parking does not revive it"
    );
    assert_eq!(f.on_card().unwrap().id, intent.id, "the un-parked card says why");

    let db = crate::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Parked project").id;
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product)
                .name("Later")
                .no_design_task(true)
                .build(),
        )
        .unwrap()
        .id;
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(&product)
                .project_id(&project)
                .name("Member")
                .autostart(false)
                .build(),
        )
        .unwrap()
        .id;
    db.update_work_item(
        &task,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let intent = db.record_merge_intent(&task, PR, Some("head-1")).unwrap();
    db.park_work_item_as_actor(&project, true, None, "human").unwrap();
    let ended = query_intent(&db.connect().unwrap(), "id = ?1", [&intent.id])
        .unwrap()
        .unwrap();
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_PARKED));
}

#[test]
fn requested_changes_and_unrelated_blocks_end_the_request() {
    let f = fixture();
    let intent = f.request();
    f.db.update_task_pr_poll_state(
        &f.task,
        PrPollStateInput {
            caller: "merge_intent_test",
            ci_required_state: "success",
            review_required_state: "changes_requested",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-1"),
            ..Default::default()
        },
    )
    .unwrap();
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_CHANGES_REQUESTED));

    let f = fixture();
    let intent = f.request();
    f.patch(WorkItemPatch {
        status: Some("blocked".into()),
        blocked_reason: Some("dependency".into()),
        ..Default::default()
    });
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_BLOCKED));
}

#[test]
fn an_observed_merge_ends_the_request_as_merged_before_the_card_finishes() {
    let f = fixture();
    let intent = f.request();
    f.db.retire_github_merge_intent(&f.task, PR, "merged").unwrap();
    f.db.mark_chore_pr_merged(&f.task, PR).unwrap();
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_MERGED);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_MERGED));

    // A late probe of a PR the item is no longer bound to ends nothing.
    let f = fixture();
    let intent = f.request();
    f.db.retire_github_merge_intent(&f.task, "https://github.com/example/repo/pull/7", "merged")
        .unwrap();
    assert!(f.stored(&intent.id).is_active());

    // A card finished some other way still ends its request.
    let f = fixture();
    let intent = f.request();
    f.db.mark_chore_pr_closed_unmerged(&f.task, PR).unwrap();
    let ended = f.stored(&intent.id);
    assert_eq!(ended.status, MERGE_INTENT_CLOSED);
    assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_TASK_FINISHED));
}

#[test]
fn ending_by_id_never_touches_the_request_that_replaced_it() {
    let f = fixture();
    let first = f.request();
    let second = f.request();
    let end = MergeIntentEnd {
        status: MERGE_INTENT_NEEDS_REVIEW,
        reason: MERGE_INTENT_REASON_OWNER_DECLINED,
        detail: Some("The PR changed.".into()),
        decided_head_sha: Some("head-2".into()),
    };
    assert!(!f.db.end_merge_intent(&first.id, &end).unwrap(), "already superseded");
    assert!(f.stored(&second.id).is_active());
    assert!(f.db.end_merge_intent(&second.id, &end).unwrap());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, second.id);
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(shown.decided_head_sha.as_deref(), Some("head-2"));
    assert_eq!(shown.detail.as_deref(), Some("The PR changed."));
    assert!(shown.ended_at.is_some());
}

#[test]
fn writes_to_the_table_are_journaled_as_board_input_changes() {
    let f = fixture();
    let conn = f.db.connect().unwrap();
    let journaled = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM board_changes WHERE source = 'merge_intents' AND item_id = ?1",
            [&f.task],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(journaled(&conn), 0);
    drop(conn);
    let intent = f.request();
    let conn = f.db.connect().unwrap();
    let after_request = journaled(&conn);
    assert!(after_request > 0);
    drop(conn);
    f.db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_LAPSED,
            reason: MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
            detail: None,
            decided_head_sha: None,
        },
    )
    .unwrap();
    assert!(journaled(&f.db.connect().unwrap()) > after_request);
}

#[test]
fn upgrading_to_lasting_endings_keeps_sentences_and_marks_history_traced() {
    let f = fixture();
    let old = f.request();
    f.db.end_merge_intent(
        &old.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_LAPSED,
            reason: MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
            detail: Some("Merge again when ready.".into()),
            decided_head_sha: Some("head-1".into()),
        },
    )
    .unwrap();
    let standing = f.request();
    let conn = f.db.connect().unwrap();
    // Rebuild the schema as shipped before this migration, with one
    // request that ended long ago and one still standing.
    migrate(&conn).unwrap();
    migrate_dequeue_tracking(&conn).unwrap();
    conn.execute_batch(
        "DROP INDEX merge_intents_untraced_idx;
         ALTER TABLE merge_intents DROP COLUMN traced_at;",
    )
    .unwrap();
    let journaled_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM board_changes", [], |row| row.get(0))
        .unwrap();

    migrate_rearm(&conn).unwrap();

    let triggers: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name IN ('tasks', 'merge_intents') AND name LIKE '%merge_intents%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        triggers,
        [
            "board_changes_merge_intents_DELETE",
            "board_changes_merge_intents_INSERT",
            "board_changes_merge_intents_UPDATE",
            "merge_intents_clear_dequeue_on_end",
            "merge_intents_end_automatic_on_head_move",
            "merge_intents_end_on_revision",
            "merge_intents_follow_task",
            "merge_intents_withdraw_submission_on_end",
        ],
        "the card-clearing head-move trigger is gone, dequeue-clear remains, and the board journal is whole"
    );
    let journaled_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM board_changes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        journaled_after, journaled_before,
        "marking history traced is not a board change"
    );
    let traced = |id: &str| -> Option<String> {
        conn.query_row("SELECT traced_at FROM merge_intents WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert!(
        traced(&old.id).is_some(),
        "a request that ended before the upgrade is history"
    );
    assert!(
        traced(&standing.id).is_none(),
        "a standing request has nothing to trace yet"
    );
    drop(conn);
    assert_eq!(
        f.db.trace_ended_merge_intents().unwrap(),
        0,
        "history is not logged as news"
    );

    // The upgraded trigger ends the standing request and later fixes
    // leave its sentence alone.
    f.revision("pr_review:exec_1");
    f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}later"));
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, standing.id);
    assert_eq!(shown.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(f.db.trace_ended_merge_intents().unwrap(), 1);
}

#[test]
fn every_ending_is_logged_once_with_its_reason_whoever_made_it() {
    let log = crate::test_support::TraceLog::default();
    {
        let _capturing = log.install();
        // Ended by a trigger on `tasks`, which cannot log.
        let by_trigger = fixture();
        by_trigger.request();
        by_trigger.revision("pr_review:exec_1");
        assert_eq!(by_trigger.db.trace_ended_merge_intents().unwrap(), 1);
        assert_eq!(by_trigger.db.trace_ended_merge_intents().unwrap(), 0, "logged once");

        // Ended by the engine, and replaced by a new request.
        let by_engine = fixture();
        let first = by_engine.request();
        by_engine
            .db
            .end_merge_intent(
                &first.id,
                &MergeIntentEnd {
                    status: MERGE_INTENT_NEEDS_REVIEW,
                    reason: MERGE_INTENT_REASON_OWNER_DECLINED,
                    detail: Some("Review before merging again: the PR changed.".into()),
                    decided_head_sha: Some("head-2".into()),
                },
            )
            .unwrap();
        by_engine.request();
        by_engine.request();
        assert_eq!(by_engine.db.trace_ended_merge_intents().unwrap(), 2);
        assert_eq!(by_engine.db.trace_ended_merge_intents().unwrap(), 0);
    }
    assert_eq!(
        log.count(&[
            "merge intent: request ended",
            MERGE_INTENT_INVALIDATED,
            MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
            "the automatic review asked for changes",
        ]),
        1
    );
    assert_eq!(
        log.count(&[
            "merge intent: request ended",
            MERGE_INTENT_REASON_OWNER_DECLINED,
            "head-2",
        ]),
        1
    );
    assert_eq!(
        log.count(&[
            "merge intent: request ended",
            MERGE_INTENT_SUPERSEDED,
            MERGE_INTENT_REASON_NEW_REQUEST,
        ]),
        1
    );
    assert_eq!(log.count(&["merge intent: request ended"]), 3);
}

#[test]
fn an_automatic_fix_revision_is_logged_as_keeping_the_request() {
    let log = crate::test_support::TraceLog::default();
    {
        let _capturing = log.install();
        let f = fixture();
        f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}no-request"));
        f.request();
        f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt-1"));
        f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt-2"));
        f.revision("pr_review:exec_1");
        f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}after-it-ended"));
    }
    let kept = "merge intent: request kept; an automatic fix revision started for it";
    assert_eq!(log.count(&[kept]), 2, "only while a request stands");
    assert_eq!(log.count(&[kept, "ci-fix:attempt-1"]), 1);
    assert_eq!(log.count(&[kept, "merge-conflict:attempt-2"]), 1);
}

#[test]
fn a_merge_requested_again_is_recorded_against_the_standing_request() {
    let f = fixture();
    let intent = f.request();
    assert_eq!(
        f.db.record_merge_intent_rearm(&intent.id, "head-2").unwrap(),
        MergeIntentRearm::Recorded { automatic_merges: 1 }
    );
    let standing = f.stored(&intent.id);
    assert!(standing.is_active(), "the same request, on its next attempt");
    assert_eq!(
        standing.approved_head_sha.as_deref(),
        Some("head-1"),
        "what the person approved"
    );
    assert_eq!(
        standing.decided_head_sha.as_deref(),
        Some("head-2"),
        "what was merged instead"
    );
    assert_eq!(standing.automatic_merges, 1);
    let submitted = f.db.get_active_github_merge_intent(&f.task, PR).unwrap().unwrap();
    assert_eq!(submitted.head_sha, "head-2");
    let queued: Option<String> =
        f.db.connect()
            .unwrap()
            .query_row("SELECT merge_queue_state FROM tasks WHERE id = ?1", [&f.task], |row| {
                row.get(0)
            })
            .unwrap();
    assert_eq!(queued.as_deref(), Some("queued"), "the card is back in Merging");
    assert_eq!(f.on_card().unwrap().automatic_merges, 1);
}

#[test]
fn a_merge_requested_again_is_not_recorded_for_a_request_that_no_longer_stands() {
    // The person asked again meanwhile: their request owns the merge.
    let f = fixture();
    let first = f.request();
    let second = f.request();
    assert_eq!(
        f.db.record_merge_intent_rearm(&first.id, "head-2").unwrap(),
        MergeIntentRearm::Superseded
    );
    assert_eq!(f.stored(&second.id).automatic_merges, 0);
    assert!(f.db.get_active_github_merge_intent(&f.task, PR).unwrap().is_none());

    // The request ended meanwhile: nobody is asking for the merge.
    let f = fixture();
    let intent = f.request();
    f.db.park_work_item_as_actor(&f.task, true, Some("later"), "human")
        .unwrap();
    assert_eq!(
        f.db.record_merge_intent_rearm(&intent.id, "head-2").unwrap(),
        MergeIntentRearm::Ended
    );
    assert!(f.db.get_active_github_merge_intent(&f.task, PR).unwrap().is_none());
    assert_eq!(f.stored(&intent.id).automatic_merges, 0);
    assert_eq!(
        f.db.record_merge_intent_rearm("mi_unknown", "head-2").unwrap(),
        MergeIntentRearm::Ended
    );
}

impl Fixture {
    /// A conflict resolution that started from `before`.
    fn conflict_from(&self, before: &str) -> String {
        self.db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&self.product)
                    .work_item_id(&self.task)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger(format!("base-{before}"))
                    .head_sha_before(before)
                    .build(),
            )
            .unwrap()
            .unwrap()
            .id
    }

    /// A PR-branch CI fix that started from `before`.
    fn ci_fix_from(&self, before: &str) -> String {
        self.db
            .insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&self.product)
                    .work_item_id(&self.task)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(before)
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[]")
                    .failure_kind("pr_branch_ci")
                    .build(),
            )
            .unwrap()
            .unwrap()
            .id
    }
}

#[test]
fn the_head_chain_needs_every_step_from_the_approved_head_to_the_current_one() {
    let f = fixture();
    let intent = f.request();
    let chain = |head: &str| f.db.merge_intent_head_chain(&intent, Some(head)).unwrap();
    assert_eq!(chain("head-1"), Some(vec!["head-1".to_owned()]), "nothing moved");
    assert_eq!(chain("head-2"), None, "a move with no fix to account for it");

    // A conflict resolution that failed without pushing accounts for nothing.
    let failed = f.conflict_from("head-1");
    f.db.mark_conflict_resolution_failed(&failed, "worker_gave_up").unwrap();
    assert_eq!(chain("head-9"), None, "an outside push after a failed attempt");

    // Started but never finished: no head was produced either.
    f.ci_fix_from("head-1");
    assert_eq!(chain("head-9"), None);
}

#[test]
fn a_verified_requeue_hop_is_accounted_for() {
    let f = fixture();
    const FROM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TO: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const QUEUE: &str = "cccccccccccccccccccccccccccccccccccccccc";
    let intent = f.db.record_merge_intent(&f.task, PR, Some(FROM)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2 WHERE id = ?1",
            [&intent.id],
        )
        .unwrap();
    let intent = f.stored(&intent.id);
    let ci =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&f.task)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger(format!("mq:{FROM}"))
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks(r#"[{"name":"bazel-build-test","target_url":"https://buildkite.com/example/1"}]"#)
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha(QUEUE)
                .build(),
        )
        .unwrap()
        .unwrap();
    let revision =
        f.db.create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&f.task)
                .description("queue fix")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}{}", ci.id))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    f.db.set_ci_remediation_revision_task_id(&ci.id, &revision.id).unwrap();
    let execution = crate::test_support::create_ready_chore_execution(&f.db, revision.id.clone());
    let now = chrono::DateTime::from_timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
        0,
    )
    .unwrap()
    .to_rfc3339();
    let payload = RunDoneProposalPayload {
        outcome: RunDoneOutcome::Delivered,
        summary: "Verified and requeued".into(),
        question: None,
        queue_ci_evidence: Some(
            QueueCiEvidence::builder()
                .main_sha("dddddddddddddddddddddddddddddddddddddddd")
                .verified_head_sha(TO)
                .queue_sha(QUEUE)
                .queue_base_sha("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
                .runs(vec![QueueCiRun {
                    check_name: "bazel-build-test".into(),
                    source_url: "https://buildkite.com/example/1".into(),
                    command: "bazel test //tools/boss/engine/core:engine_lib_test".into(),
                    exit_code: 0,
                    output: "passed".into(),
                    coverage: "whole job".into(),
                }])
                .queue_entry_id("MQE_receipt")
                .queue_entry_enqueued_at(now)
                .build(),
        ),
        superseded_by: None,
    };
    let applied =
        f.db.submit_worker_proposal(crate::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &revision.id,
            kind: ProposalKind::RunDone,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "verified-requeue",
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        applied.state,
        ProposalState::Applied,
        "{}",
        applied.decision_reason.unwrap_or_default()
    );
    assert_eq!(
        f.db.get_ci_remediation(&ci.id)
            .unwrap()
            .unwrap()
            .failure_reason
            .as_deref(),
        Some("verified_requeue")
    );
    assert_eq!(
        f.db.merge_intent_head_chain(&intent, Some(TO)).unwrap(),
        Some(vec![FROM.to_owned(), TO.to_owned()])
    );
}

#[test]
fn a_push_beside_a_successful_fix_is_not_accounted_for() {
    let f = fixture();
    let intent = f.request();
    let conflict = f.conflict_from("head-1");
    f.db.mark_conflict_resolution_succeeded(&conflict, Some("head-2"))
        .unwrap();
    let ci = f.ci_fix_from("head-2");
    f.db.mark_ci_remediation_succeeded(&ci, Some("head-3")).unwrap();
    let chain = |head: &str| f.db.merge_intent_head_chain(&intent, Some(head)).unwrap();
    assert_eq!(
        chain("head-3"),
        Some(vec!["head-1".to_owned(), "head-2".to_owned(), "head-3".to_owned()])
    );
    assert_eq!(chain("head-2").unwrap().len(), 2, "a shorter prefix is also a chain");
    assert_eq!(chain("head-4"), None, "someone pushed after the last fix");
    assert_eq!(f.db.merge_intent_head_chain(&intent, None).unwrap(), None);
}

#[test]
fn the_review_clears_a_head_only_with_a_clean_verdict_or_a_no_op_skip() {
    use crate::{
        REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, REVIEW_GATE_OUTCOME_GAVE_UP,
        REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
    };
    let verdict = |f: &Fixture, head: &str, gate_outcome: &'static str| {
        let execution =
            f.db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&f.task)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let conn = f.db.connect().unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &f.task,
            &ReviewVerdictInput {
                head_sha: Some(head.to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome,
            },
        )
        .unwrap();
    };
    let unchanged = ["head-1".to_owned()];
    let clearance = |f: &Fixture| f.db.merge_intent_review_clearance(&f.task, Some(&unchanged)).unwrap();

    let f = fixture();
    assert_eq!(clearance(&f), MergeIntentReviewClearance::NotCleared, "never reviewed");
    // A verdict for a head the PR has moved past says nothing about this one.
    verdict(&f, "head-0", REVIEW_GATE_OUTCOME_COMPLETED_CLEAN);
    assert_eq!(clearance(&f), MergeIntentReviewClearance::NotCleared);

    for (gate_outcome, expected) in [
        (
            REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            MergeIntentReviewClearance::ReviewedClean,
        ),
        (
            REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            MergeIntentReviewClearance::NothingToReview,
        ),
        (
            REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
            MergeIntentReviewClearance::NotCleared,
        ),
        (
            REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            MergeIntentReviewClearance::NotCleared,
        ),
        (REVIEW_GATE_OUTCOME_GAVE_UP, MergeIntentReviewClearance::NotCleared),
    ] {
        let f = fixture();
        verdict(&f, "head-1", gate_outcome);
        assert_eq!(clearance(&f), expected, "{gate_outcome}");
    }

    // Findings at the head are not cleared by a later skip of that head.
    let f = fixture();
    verdict(&f, "head-1", REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS);
    verdict(&f, "head-1", REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    assert_eq!(clearance(&f), MergeIntentReviewClearance::NotCleared);
}

#[test]
fn delta_dispatch_due_paces_failed_batches_but_not_the_first_hold() {
    let f = fixture();
    let intent = f.request();
    assert!(
        f.db.merge_intent_delta_dispatch_due(&intent.id, "head-1", true)
            .unwrap(),
        "missing attempt row is due"
    );

    assert!(f.db.hold_merge_intent_for_delta_review(&intent.id, "head-1").unwrap());
    assert!(
        f.db.merge_intent_delta_dispatch_due(&intent.id, "head-1", true)
            .unwrap(),
        "first hold with attempts=0 must still be due"
    );

    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET attempts = 1, last_attempt = unixepoch()
             WHERE intent_id = ?1 AND head_sha = 'head-1'",
            [&intent.id],
        )
        .unwrap();
    assert!(
        f.db.merge_intent_delta_dispatch_due(&intent.id, "head-1", true)
            .unwrap(),
        "a significance-review claim with empty detail must still be due"
    );

    f.db.record_merge_intent_delta_review_batch(&intent.id, "head-1", "batch-1")
        .unwrap();
    assert!(
        !f.db
            .merge_intent_delta_dispatch_due(&intent.id, "head-1", true)
            .unwrap(),
        "a just-recorded batch must wait out the attempt-scaled delay"
    );

    assert!(
        f.db.merge_intent_delta_dispatch_due(&intent.id, "head-1", false)
            .unwrap(),
        "turning off batch pacing restores immediate redispatch"
    );

    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000 WHERE intent_id = ?1",
            [&intent.id],
        )
        .unwrap();
    assert!(
        f.db.merge_intent_delta_dispatch_due(&intent.id, "head-1", true)
            .unwrap(),
        "after the delay the next batch is due"
    );
}

#[test]
fn delta_dispatch_due_caps_only_dispatch_errors() {
    let f = fixture();
    let intent = f.request();
    f.db.hold_merge_intent_for_delta_review(&intent.id, "head-1").unwrap();
    for attempt in 0..3 {
        f.db.record_merge_intent_delta_review_batch(&intent.id, "head-1", &format!("missing-batch-{attempt}"))
            .unwrap();
    }
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000 WHERE intent_id = ?1",
            [&intent.id],
        )
        .unwrap();
    for pace_batches in [true, false] {
        assert!(
            f.db.merge_intent_delta_dispatch_due(&intent.id, "head-1", pace_batches)
                .unwrap(),
            "missing or stale batch must not silently exhaust dispatch"
        );
    }
    f.db.record_merge_intent_delta_dispatch_error(&intent.id, "head-1", "dispatch unavailable")
        .unwrap();
    for pace_batches in [true, false] {
        assert!(
            !f.db
                .merge_intent_delta_dispatch_due(&intent.id, "head-1", pace_batches)
                .unwrap(),
            "dispatch error cap is preserved regardless of the batch pacing switch"
        );
    }
}
