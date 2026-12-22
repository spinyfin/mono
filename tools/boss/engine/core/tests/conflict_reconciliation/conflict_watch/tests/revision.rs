use super::helpers::*;
use boss_work_db::WorkDbTestCreators;
use boss_work_db_fixtures::WorkDbFixtures;

// ----- Phase 3 cutover: engine-triggered revision as the fix vehicle -----

#[tokio::test]
async fn detection_spawns_revision_and_stamps_attempt() {
    // A genuinely-new conflict creates a `kind=revision` task (parent =
    // chore, merge-conflict provenance), stamps the ledger row's
    // `revision_task_id`, creates NO bespoke conflict_resolution execution,
    // and leaves the parent in `in_review` (new-model parent-state).
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/30";
    let (product, chore) = make_in_review(&db, "C-rev-spawn", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );

    // Parent stays in_review — the revision card is the Doing card.
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(
        status,
        TaskStatus::InReview,
        "parent must stay in Review while revision is in flight"
    );
    assert!(reason.is_none());

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    assert_eq!(attempt.status, "pending");
    let rev_id = attempt
        .revision_task_id
        .clone()
        .expect("the producer must stamp revision_task_id on the attempt");

    let revision = match db.get_work_item(&rev_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(revision.kind, TaskKind::Revision);
    assert_eq!(revision.parent_task_id.as_deref(), Some(chore.as_str()));
    assert_eq!(revision.created_via, format!("merge-conflict:{}", attempt.id));
    assert_eq!(revision.description, "Resolve merge conflict against main");

    // No bespoke conflict_resolution execution: the revision rides the
    // reconcile loop's revision_implementation dispatch instead.
    let ready = db.list_ready_executions().unwrap();
    assert!(
        !ready.iter().any(|e| e.kind == ExecutionKind::ConflictResolution),
        "cutover must not create a conflict_resolution execution; got {ready:?}",
    );
}

#[tokio::test]
async fn spawned_revision_inherits_critical_priority_from_chain_root() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/31";
    let (product, chore) = make_in_review(&db, "C-rev-critical", pr);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET priority = 'critical', critical_set_by = 'human', critical_set_at = '2026-10-29T00:00:00Z' WHERE id = ?1",
            rusqlite::params![chore],
        )
        .unwrap();
    let pub_ = Arc::new(RecordingPublisher::default());

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    let rev_id = attempt.revision_task_id.expect("revision_task_id must be set");
    let revision = match db.get_work_item(&rev_id).unwrap() {
        WorkItem::Task(t) => t,
        other => panic!("expected revision task, got {other:?}"),
    };
    assert_eq!(revision.priority, "critical");
    assert_eq!(
        revision.critical_set_by.as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
    );
    assert_eq!(revision.critical_set_at.as_deref(), Some("2026-10-29T00:00:00Z"));
}

#[tokio::test]
async fn detection_idempotent_does_not_double_spawn_revision() {
    // Re-firing on the same base sha reuses the existing attempt (whose
    // revision_task_id is already set) and spawns no second revision.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/31";
    let (product, chore) = make_in_review(&db, "C-rev-idem", pr);
    let pub_ = Arc::new(RecordingPublisher::default());

    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;
    // Reset to in_review so the second probe re-enters the primary flip
    // path with the same base sha (UNIQUE collision on the ledger).
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &open_checker(),
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;

    let attempts = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(attempts.len(), 1, "same base sha must not stack attempts");
    let revision_backed = attempts.iter().filter(|r| r.revision_task_id.is_some()).count();
    assert_eq!(revision_backed, 1, "exactly one revision-backed attempt");
}

#[tokio::test]
async fn spawned_revision_pins_standard_reasoning_regardless_of_chain_root() {
    // Engine-minted merge-conflict revisions must classify by their own
    // shape (a rebase — a described diff) rather than inheriting the chain
    // root's `reasoning`. Give the chain root `investigation` and confirm
    // the spawned revision still comes back `standard`.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/34";
    let (product, chore) = make_in_review(&db, "C-rev-reasoning", pr);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET reasoning = 'investigation' WHERE id = ?1", [&chore])
        .unwrap();
    let pub_ = Arc::new(RecordingPublisher::default());

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("a pending attempt row must exist");
    let rev_id = attempt.revision_task_id.clone().expect("revision must be stamped");
    let revision = task(&db, &rev_id);
    assert_eq!(
        revision.reasoning,
        Some(boss_protocol::ReasoningMode::Standard),
        "merge-conflict revision must not inherit the investigation-shaped chain root"
    );
}

#[tokio::test]
async fn create_revision_failure_abandons_attempt() {
    // When the create-time gate refuses (parent PR no longer open, R4),
    // the producer marks the ledger row `abandoned` so it never strands
    // as a pending attempt with no fix vehicle, and spawns no revision.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/33";
    let (product, chore) = make_in_review(&db, "C-rev-fail", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    let closed = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::ClosedUnmerged);

    on_conflict_detected(
        &db,
        pub_.as_ref(),
        None,
        &closed,
        &candidate(&product, &chore, pr),
        &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
    )
    .await;

    // The parent flip precedes the gate, so the chore is still blocked;
    // the poller's merged/closed handling reconciles it on a later sweep.
    let (status, reason) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::Blocked);
    assert_eq!(reason.as_deref(), Some("merge_conflict"));

    let attempts = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "abandoned");
    let expected_reason = format!(
        "revision_create_failed: {}",
        crate::work::RevisionGateError::closed(&task(&db, &chore), pr)
    );
    assert_eq!(attempts[0].failure_reason.as_deref(), Some(expected_reason.as_str()));
    let parent = task(&db, &chore);
    assert!(parent.blocked_detail.as_deref().unwrap().contains(&expected_reason));
    let attention = db.list_attention_items_for_work_item(&chore).unwrap();
    assert_eq!(attention.len(), 1);
    assert!(attention[0].body_markdown.contains(&expected_reason));
    assert!(attempts[0].revision_task_id.is_none());
}

/// Case 1 intermittency: a CONFLICTING PR whose chain already has
/// `in_review` revisions (review findings that already pushed) must still
/// mint a runnable conflict-resolution revision. Gating on those
/// in_review siblings waits for the parent PR to merge — which it cannot
/// while conflicting.
#[tokio::test]
async fn detection_mints_runnable_revision_when_in_review_siblings_exist() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/1508";
    let (product, chore) = make_in_review(&db, "C-open-revs", pr);
    let checker = open_checker();
    let prior = db
        .fixture_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(chore.clone())
                .description("PR review: 8 finding(s)")
                .build(),
            &checker,
        )
        .unwrap();
    db.update_work_item(
        &prior.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &checker,
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("conflict attempt");
    let rev_id = attempt.revision_task_id.clone().expect("revision stamped");
    let revision = task(&db, &rev_id);
    assert_eq!(revision.description, "Resolve merge conflict against main");
    assert_ne!(
        revision.status,
        TaskStatus::Blocked,
        "must not wait on in_review siblings"
    );
    let conn = db.connect().unwrap();
    let prereqs = crate::work_dependencies::prerequisites_of(&conn, &rev_id, Some("blocks")).unwrap();
    assert!(
        prereqs.iter().all(|e| e.prerequisite_id != prior.id),
        "conflict revision must not gate on an in_review sibling"
    );
}

#[tokio::test]
async fn a_requested_merge_keeps_its_paused_label_through_the_revision_handoff_until_the_conflict_lifts() {
    // The user asked for a merge, then the conflict is handed to a revision
    // (maybe_spawn_conflict_revision + unblock_for_revision). The parent is back
    // in review but the card must keep saying why the merge stopped; the label
    // goes only when the conflict is really retired through `on_resolved`.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/32";
    let (product, chore) = make_in_review(&db, "C-rev-label", pr);
    let pub_ = Arc::new(RecordingPublisher::default());
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&chore)
            .pr_url(pr)
            .head_sha("old-head")
            .build(),
        "{}",
    )
    .unwrap();
    let detail = |db: &WorkDb| task(db, &chore).merge_queue_detail;

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &open_checker(),
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );
    let (status, _) = chore_status(&db, &chore);
    assert_eq!(status, TaskStatus::InReview);
    let handed_off = detail(&db).expect("the paused label must survive the handoff");
    assert!(handed_off.contains("Merge paused"), "{handed_off}");

    assert!(on_resolved(&db, pub_.as_ref(), None, &candidate(&product, &chore, pr), &[], "", "").await);
    assert_eq!(detail(&db), None, "retiring the signal must clear the paused label");
}
