use super::helpers::*;
use boss_engine_runtime::conflict_watch::{
    LiveWorkerNotifier,
    test_support::{
        ConflictDetectOptions, ConflictRevisionSpawnOptions, ConflictSpawn,
        detect_with_options as on_conflict_detected_with_options, spawn_revision as maybe_spawn_conflict_revision,
    },
};
use boss_engine_runtime::feature_flags as boss_feature_flags;
use boss_protocol::CreateRevisionInput;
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
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE work_item_id = ?1 AND kind = 'revision_implementation'",
            [&prior.id],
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

#[tokio::test]
async fn detection_absorbs_conflict_into_pending_findings_revision_without_minting_second_revision() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/3401";
    let (product, chore) = make_in_review(&db, "C-pending-findings", pr);
    let checker = open_checker();

    // Pending review-findings revision on the PR (`todo` with a `ready` writer execution).
    let findings = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(chore.clone())
                .description("PR review: 8 finding(s)")
                .created_via("pr_review:exec_findings_3401")
                .build(),
            &checker,
        )
        .unwrap();
    assert_eq!(findings.status, TaskStatus::Todo);
    let findings_execs = db.list_executions(Some(&findings.id)).unwrap();
    assert_eq!(findings_execs.len(), 1);
    assert_eq!(findings_execs[0].status, boss_protocol::ExecutionStatus::Ready);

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
        .await,
        "conflict detection must record the conflict and arm the in-flight signal"
    );

    // No second revision was minted: only the pending findings revision exists under the chore.
    let revisions: Vec<String> = {
        let conn = db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision' AND deleted_at IS NULL")
            .unwrap();
        stmt.query_map([&chore], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        revisions,
        vec![findings.id.clone()],
        "must not mint a separate conflict revision while a findings revision is pending"
    );

    // Parent remains `in_review` and the conflict attempt links to the absorbing findings revision.
    let (parent_status, parent_reason) = chore_status(&db, &chore);
    assert_eq!(parent_status, TaskStatus::InReview);
    assert!(parent_reason.is_none());
    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("active conflict attempt must be recorded");
    assert_eq!(attempt.revision_task_id.as_deref(), Some(findings.id.as_str()));
    assert_eq!(
        db.list_executions(Some(&findings.id)).unwrap()[0].status,
        boss_protocol::ExecutionStatus::Ready,
        "pending findings revision execution must remain ready"
    );

    // Repeat sweep at the same SHA is an idempotent no-op.
    assert!(
        !on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &checker,
            &candidate(&product, &chore, pr),
            &probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only())),
        )
        .await
    );
    assert_eq!(
        db.list_conflict_resolutions(None, &[], Some(&chore), None)
            .unwrap()
            .len(),
        1
    );

    // Retiring the conflict signal must mark the attempt `succeeded` WITHOUT archiving the findings revision.
    assert!(on_resolved(&db, pub_.as_ref(), None, &candidate(&product, &chore, pr), &[], "", "").await);
    let retired = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(retired.status, "succeeded");
    let findings_after = task(&db, &findings.id);
    assert_eq!(findings_after.status, TaskStatus::Todo);
    assert!(
        findings_after.deleted_at.is_none(),
        "retiring an absorbed conflict attempt must never archive/tombstone the normal findings revision"
    );
    assert!(!db.has_live_conflict_revision_for_pr(pr).unwrap());
    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &checker,
            &candidate(&product, &chore, pr),
            &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "new-head"),
        )
        .await
    );
    let fresh = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
    assert_ne!(fresh.id, attempt.id);
    assert_eq!(fresh.revision_task_id.as_deref(), Some(findings.id.as_str()));
}

#[derive(Default)]
struct RecordingLiveWorkerNotifier {
    delivered: std::sync::Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl LiveWorkerNotifier for RecordingLiveWorkerNotifier {
    async fn notify_live_worker(&self, execution_id: &str, text: String) {
        self.delivered.lock().unwrap().push((execution_id.to_owned(), text));
    }
}

struct NoMechanicalCube;

crate::stub_cube_client! { NoMechanicalCube {
    async fn ensure_repo(&self, _origin: &str) -> anyhow::Result<CubeRepoHandle> {
        panic!("a running absorbing revision must bypass mechanical remediation");
    }
} }

#[tokio::test]
async fn inline_ladder_absorbs_running_findings_revision() {
    running_findings_absorption(false).await;
}

#[tokio::test]
async fn deferred_ladder_absorbs_running_findings_revision() {
    running_findings_absorption(true).await;
}

async fn running_findings_absorption(deferred: bool) {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let pr = "https://github.com/spinyfin/mono/pull/3402";
    let (product, chore) = make_in_review(&db, "C-running-findings", pr);
    let checker = open_checker();

    let findings = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(chore.clone())
                .description("PR review: 3 finding(s)")
                .created_via("pr_review:exec_findings_3402")
                .build(),
            &checker,
        )
        .unwrap();
    let running_exec_id = db.list_executions(Some(&findings.id)).unwrap()[0].id.clone();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&findings.id])
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE work_item_id = ?1",
            [&findings.id],
        )
        .unwrap();

    let pub_ = Arc::new(RecordingPublisher::default());
    db.record_merge_intent(&chore, pr, None).unwrap();
    let notifier = RecordingLiveWorkerNotifier::default();
    let cube = Arc::new(NoMechanicalCube);
    let job =
        boss_engine_runtime::conflict_remediation::LadderRemediationJob::new(db.clone(), pub_.clone(), cube.clone())
            .with_pr_checker(Arc::new(open_checker()));
    let queue = boss_engine_runtime::conflict_remediation::ConflictRemediationQueue::new(Arc::new(job));
    let remediation = || {
        if deferred {
            ConflictRemediationMode::Deferred(&queue)
        } else {
            ConflictRemediationMode::Inline {
                cube: cube.as_ref(),
                carry_policy: Default::default(),
            }
        }
    };
    assert!(
        on_conflict_detected_with_options(
            &db,
            pub_.as_ref(),
            &checker,
            &candidate(&product, &chore, pr),
            &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-1"),
            ConflictDetectOptions {
                feature_flags: None,
                remediation: remediation(),
                live_worker_notifier: Some(&notifier),
            },
        )
        .await
    );

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("active conflict attempt");
    assert_eq!(attempt.revision_task_id.as_deref(), Some(findings.id.as_str()));

    assert_eq!(
        queue.tracked_len(),
        0,
        "absorption must happen before queueing a ladder job"
    );

    // The running absorbing worker must receive a non-interrupting mid-run rebase notice
    // and remain running (not failed) so it can resolve the conflict in the same pass.
    assert!(
        !on_conflict_detected_with_options(
            &db,
            pub_.as_ref(),
            &checker,
            &candidate(&product, &chore, pr),
            &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-1"),
            ConflictDetectOptions {
                feature_flags: None,
                remediation: remediation(),
                live_worker_notifier: Some(&notifier),
            },
        )
        .await
    );
    let delivered = notifier.delivered.lock().unwrap().clone();
    assert_eq!(
        delivered.len(),
        1,
        "expected one mid-run conflict notice: {delivered:?}"
    );
    assert_eq!(delivered[0].0, running_exec_id);
    assert!(delivered[0].1.contains("[merge-conflict]"), "{}", delivered[0].1);
    assert!(
        delivered[0].1.contains("workspace local-rebase --pr 3402"),
        "{}",
        delivered[0].1
    );
    assert!(delivered[0].1.contains("pr update"), "{}", delivered[0].1);
    assert!(delivered[0].1.contains("MERGEABLE"), "{}", delivered[0].1);
    assert_eq!(
        db.get_execution(&running_exec_id).unwrap().status,
        boss_protocol::ExecutionStatus::Running,
        "delivering the mid-run notice must leave the running execution live"
    );

    let count_revisions = || -> Vec<String> {
        let conn = db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision' AND deleted_at IS NULL ORDER BY created_at ASC, id ASC")
            .unwrap();
        stmt.query_map([&chore], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        count_revisions(),
        vec![findings.id.clone()],
        "must not mint a separate conflict revision while a findings revision is running"
    );

    // If the running findings revision fails without resolving the conflict, the next sweep
    // supersedes the absorbed attempt, keeps the failed findings revision intact, and mints
    // a dedicated conflict revision now that no live revision remains on the PR.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1",
            [&findings.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&findings.id],
        )
        .unwrap();

    assert!(
        on_conflict_detected(
            &db,
            pub_.as_ref(),
            None,
            &checker,
            &candidate(&product, &chore, pr),
            &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-2"),
        )
        .await
    );

    let failed_findings = task(&db, &findings.id);
    assert_eq!(failed_findings.status, TaskStatus::Blocked);
    assert_eq!(failed_findings.blocked_reason.as_deref(), Some("worker_failed"));
    assert!(
        failed_findings.deleted_at.is_none(),
        "superseding an absorbed attempt must not archive the failed findings revision"
    );

    let fresh_attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("fresh conflict attempt must spawn after absorbing revision died");
    let conflict_rev_id = fresh_attempt.revision_task_id.expect("dedicated conflict revision");
    assert_ne!(conflict_rev_id, findings.id);
    let conflict_rev = task(&db, &conflict_rev_id);
    assert_eq!(conflict_rev.description, "Resolve merge conflict against main");
}

#[tokio::test]
async fn absorption_returns_deferred_when_attempt_stamp_fails() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/3402";
    let (product, chore) = make_in_review(&db, "Parent chore", pr);
    let checker = open_checker();
    let pub_ = Arc::new(RecordingPublisher::default());

    let findings = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore)
                .description("Address PR review findings")
                .created_via("pr_review:verdict_stamp_fail")
                .build(),
            &checker,
        )
        .unwrap();
    db.reconcile_product_executions(&product).unwrap();

    let attempt = db
        .insert_conflict_resolution(boss_engine_runtime::work::ConflictResolutionInsertInput {
            product_id: product.clone(),
            work_item_id: chore.clone(),
            pr_url: pr.into(),
            pr_number: 3402,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: Some("base-1".into()),
            head_sha_before: Some("head-1".into()),
        })
        .unwrap()
        .unwrap();
    // Simulate the attempt row vanishing before `set_conflict_resolution_revision_task_id`
    // stamps the absorbing revision id (returns `Ok(None)`).
    db.connect()
        .unwrap()
        .execute("DELETE FROM conflict_resolutions WHERE id = ?1", [&attempt.id])
        .unwrap();

    let outcome = maybe_spawn_conflict_revision(
        &db,
        pub_.as_ref(),
        &checker,
        &candidate(&product, &chore, pr),
        &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-1"),
        &attempt,
        ConflictRevisionSpawnOptions {
            feature_flags: None,
            use_small_agent_profile: false,
            colliding_pr: None,
            live_worker_notifier: None,
        },
    )
    .await;
    assert_eq!(outcome, ConflictSpawn::Deferred);
    assert!(!outcome.has_fix_vehicle());

    let rev_ids: Vec<String> = {
        let conn = db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM tasks WHERE kind = 'revision' AND deleted_at IS NULL ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        rev_ids,
        vec![findings.id],
        "stamp failure must not return Absorbed or mint a duplicate conflict revision"
    );
}

#[tokio::test]
async fn queue_eviction_absorbs_into_pending_findings_revision_without_spawning_duplicate() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/3403";
    let (product, chore) = make_in_review(&db, "Parent chore", pr);
    let checker = open_checker();
    let pub_ = Arc::new(RecordingPublisher::default());

    let findings = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore)
                .description("Address PR review findings")
                .created_via("pr_review:verdict_queue_evict")
                .build(),
            &checker,
        )
        .unwrap();
    db.reconcile_product_executions(&product).unwrap();

    let mut clean_probe = probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::clean()), "head-1");
    clean_probe.base_ref_oid = Some("base-1".into());
    let handoff = on_queue_conflict_eviction(
        &db,
        pub_.as_ref(),
        &checker,
        &candidate(&product, &chore, pr),
        &clean_probe,
        Some(999),
    )
    .await;
    assert_eq!(handoff, boss_engine_merge_poller::QueueConflictHandoff::AlreadyInFlight);

    let attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("queue-eviction attempt must remain active");
    assert_eq!(
        attempt.event_source,
        boss_engine_runtime::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION
    );
    assert_eq!(attempt.revision_task_id.as_deref(), Some(findings.id.as_str()));

    let rev_ids: Vec<String> = {
        let conn = db.connect().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM tasks WHERE kind = 'revision' AND deleted_at IS NULL ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        rev_ids,
        vec![findings.id],
        "queue eviction must absorb into the pending findings revision instead of spawning a duplicate"
    );
}

#[tokio::test]
async fn blocked_dependency_absorbing_revision_does_not_churn_attempts_across_repeated_conflict_polls() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/3407";
    let (product, chore) = make_in_review(&db, "C-blocked-dep-absorb", pr);
    let checker = open_checker();
    let pub_ = Arc::new(RecordingPublisher::default());

    let findings = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&chore)
                .description("Address PR review findings")
                .created_via("pr_review:verdict_blocked_dep")
                .build(),
            &checker,
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [&findings.id],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'waiting_dependency' WHERE work_item_id = ?1",
            [&findings.id],
        )
        .unwrap();

    assert_eq!(
        db.absorbable_revision_for_work_item(&chore).unwrap().as_deref(),
        Some(findings.id.as_str())
    );

    db.record_merge_intent(&chore, pr, None).unwrap();
    let notifier = RecordingLiveWorkerNotifier::default();
    assert!(
        on_conflict_detected_with_options(
            &db,
            pub_.as_ref(),
            &checker,
            &candidate(&product, &chore, pr),
            &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), "head-1"),
            ConflictDetectOptions {
                feature_flags: None,
                remediation: ConflictRemediationMode::Disabled,
                live_worker_notifier: Some(&notifier),
            },
        )
        .await
    );
    assert!(
        notifier.delivered.lock().unwrap().is_empty(),
        "queued/blocked absorbing revisions must not receive a mid-run live-worker nudge"
    );

    let first_attempt = db
        .active_conflict_resolution_for_work_item(&chore)
        .unwrap()
        .expect("active conflict attempt must be linked to blocked:dependency revision");
    assert_eq!(first_attempt.status, "pending");
    assert_eq!(first_attempt.revision_task_id.as_deref(), Some(findings.id.as_str()));
    assert!(db.has_live_conflict_revision_for_pr(pr).unwrap());
    assert!(db.conflict_attempt_holds_live_worker(&first_attempt).unwrap());
    assert_eq!(db.retire_stale_pending_conflict_attempts(&chore, true).unwrap(), 0);

    // Repeated conflicting polls (both same head and moved head) must keep the
    // single linked attempt alive instead of superseding and churning rows.
    for head in ["head-1", "head-2", "head-3"] {
        assert!(
            !on_conflict_detected(
                &db,
                pub_.as_ref(),
                None,
                &checker,
                &candidate(&product, &chore, pr),
                &probe_with_head(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()), head),
            )
            .await,
            "repeat poll at {head} must be an idempotent no-op while blocked:dependency absorbing revision is queued"
        );
    }

    let attempts = db.list_conflict_resolutions(None, &[], Some(&chore), None).unwrap();
    assert_eq!(
        attempts.len(),
        1,
        "blocked:dependency absorbing revision must not churn conflict_resolutions rows: {attempts:?}"
    );
    assert_eq!(attempts[0].id, first_attempt.id);
    assert_eq!(attempts[0].status, "pending");
    assert_eq!(attempts[0].revision_task_id.as_deref(), Some(findings.id.as_str()));
}

#[tokio::test]
async fn disabled_absorption_mints_dedicated_fifo_revision() {
    let dir = tempdir().unwrap();
    let mut registry = boss_feature_flags::REGISTRY.clone();
    registry.extend(
        boss_engine_runtime::conflict_remediation::FLAG_DECLARATION
            .entries
            .iter()
            .map(|entry| entry.spec.clone()),
    );
    let flags = Arc::new(boss_feature_flags::FeatureFlagsStore::with_registries(
        dir.path().join("flags.toml"),
        registry,
        boss_feature_flags::EXPERIMENT_REGISTRY.clone(),
    ));
    let flag = &boss_engine_runtime::conflict_remediation::CONFLICT_ABSORB_INTO_PENDING_REVISION;
    assert!(flags.is_enabled(flag));
    flags.set(flag.name, false).unwrap();
    // Detection and queue eviction both honor the disabled flag for pending
    // and running writers, preserving FIFO without a live-worker notice.
    for (queue_eviction, running) in [(false, false), (true, false), (false, true), (true, true)] {
        let db = WorkDb::open(dir.path().join(format!("conflict-{queue_eviction}-{running}.db"))).unwrap();
        let pr = "https://github.com/spinyfin/mono/pull/3403";
        let (product, chore) = make_in_review(&db, "Parent chore", pr);
        let checker = open_checker();
        let publisher = RecordingPublisher::default();
        let findings = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&chore)
                    .description("Address review findings")
                    .created_via("pr_review:kill_switch")
                    .build(),
                &checker,
            )
            .unwrap();
        if running {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&findings.id])
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status = 'running' WHERE work_item_id = ?1",
                    [&findings.id],
                )
                .unwrap();
        }
        db.record_merge_intent(&chore, pr, None).unwrap();
        let notifier = Arc::new(RecordingLiveWorkerNotifier::default());
        let host = boss_engine_runtime::merge_poller_adapters::CoreSweepHost::with_remediation(None)
            .with_feature_flags(flags.clone());
        host.set_live_worker_notifier(notifier.clone());
        let candidate = candidate(&product, &chore, pr);
        let probe = probe(pr, PrLifecycleState::Open(OpenPrStatus::conflict_only()));
        let signal = if queue_eviction {
            boss_engine_runtime::conflict_watch::ConflictSignal::Verdict {
                source: boss_engine_runtime::merge_conflict_handoff::ConflictSource::TrunkQueueEviction,
                colliding_pr: None,
            }
        } else {
            boss_engine_runtime::conflict_watch::ConflictSignal::Mergeability {
                remediation: ConflictRemediationMode::Disabled,
            }
        };
        let started = host
            .resolve_conflict(&db, &publisher, &checker, &candidate, &probe, signal)
            .await;
        if queue_eviction {
            assert_eq!(
                started.into_handoff(),
                boss_engine_merge_poller::QueueConflictHandoff::RevisionSpawned
            );
        } else {
            assert!(started.changed());
        }
        assert!(notifier.delivered.lock().unwrap().is_empty());
        let attempt = db.active_conflict_resolution_for_work_item(&chore).unwrap().unwrap();
        let dedicated_id = attempt.revision_task_id.unwrap();
        assert_ne!(dedicated_id, findings.id);
        let WorkItem::Task(dedicated) = db.get_work_item(&dedicated_id).unwrap() else {
            panic!("expected revision")
        };
        assert!(dedicated.created_via.starts_with(CREATED_VIA_MERGE_CONFLICT_PREFIX));
        let conn = db.connect().unwrap();
        let prerequisites =
            boss_engine_runtime::work_dependencies::prerequisites_of(&conn, &dedicated_id, Some("blocks")).unwrap();
        assert!(
            prerequisites.iter().any(|edge| edge.prerequisite_id == findings.id),
            "dedicated conflict revision must wait behind earlier findings"
        );
        drop(conn);
        assert_eq!(
            db.list_executions(Some(&findings.id)).unwrap()[0].status,
            if running {
                boss_protocol::ExecutionStatus::Running
            } else {
                boss_protocol::ExecutionStatus::Ready
            }
        );
        assert_eq!(
            db.list_executions(Some(&dedicated_id)).unwrap()[0].status,
            boss_protocol::ExecutionStatus::WaitingDependency
        );
    }
}
