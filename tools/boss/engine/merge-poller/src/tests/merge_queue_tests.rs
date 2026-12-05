use super::*;

/// GitHub's GraphQL API returns `reason` in lowercase snake_case
/// ("failed_checks") even though the schema documents the enum as
/// FAILED_CHECKS.  The parser must accept the lowercase form.
#[test]
fn parse_dequeue_event_nodes_accepts_lowercase_failed_checks() {
    // Replay of mono#2692's timeline: the PR head precedes the failed queue
    // synthetic commit in the ordered connection.
    let nodes = serde_json::json!([
        {"__typename": "PullRequestCommit", "commit": {"oid": "0d9dab33152f553bfe6072ccbd6f33fad7dd9d2d"}},
        {"__typename": "RemovedFromMergeQueueEvent", "reason": "failed_checks", "beforeCommit": {"oid": "e005ddece2a840a944f5ffdfa7bad640d54af9c1", "parents": {"nodes": [{"oid": "queue-base"}]}}}
    ]);
    let events = parse_dequeue_event_nodes(nodes.as_array().unwrap());
    assert_eq!(events.len(), 1, "lowercase 'failed_checks' must be surfaced");
    assert_eq!(events[0].reason, "failed_checks");
    assert_eq!(events[0].queue_base_oid.as_deref(), Some("queue-base"));
    assert_eq!(
        events[0].pr_head_oid.as_deref(),
        Some("0d9dab33152f553bfe6072ccbd6f33fad7dd9d2d")
    );
    assert_eq!(
        events[0].before_commit_oid.as_deref(),
        Some("e005ddece2a840a944f5ffdfa7bad640d54af9c1")
    );
}

/// The schema-documented uppercase form must also be accepted for
/// forward-compatibility (in case GitHub normalises casing in future).
#[test]
fn parse_dequeue_event_nodes_accepts_uppercase_failed_checks() {
    let nodes = serde_json::json!([
        {"__typename": "HeadRefForcePushedEvent", "afterCommit": {"oid": "forced-head"}},
        {"__typename": "RemovedFromMergeQueueEvent", "reason": "FAILED_CHECKS", "beforeCommit": {"oid": "def456abc789"}}
    ]);
    let events = parse_dequeue_event_nodes(nodes.as_array().unwrap());
    assert_eq!(events.len(), 1, "uppercase 'FAILED_CHECKS' must also be surfaced");
    assert_eq!(events[0].pr_head_oid.as_deref(), Some("forced-head"));
    assert_eq!(events[0].before_commit_oid.as_deref(), Some("def456abc789"));
}

/// Every departure reason must reach the intent reconciler. The CI-remediation
/// path itself filters to `failed_checks`, so manual/conflict removals clear
/// Merging without incorrectly minting a CI revision.
#[test]
fn parse_dequeue_event_nodes_surfaces_all_departure_reasons() {
    let nodes = serde_json::json!([
        {"reason": "dequeued",       "beforeCommit": {"oid": "sha1"}},
        {"reason": "merge_conflict", "beforeCommit": {"oid": "sha2"}},
        {"reason": "queue_cleared",  "beforeCommit": {"oid": "sha3"}},
        {"reason": "failed_checks",  "beforeCommit": {"oid": "sha4"}}
    ]);
    let events = parse_dequeue_event_nodes(nodes.as_array().unwrap());
    assert_eq!(
        events.len(),
        4,
        "every dequeue reason is evidence for intent retirement"
    );
    assert_eq!(events[0].reason, "dequeued");
    assert_eq!(events[1].reason, "merge_conflict");
    assert_eq!(events[2].reason, "queue_cleared");
    assert_eq!(events[3].before_commit_oid.as_deref(), Some("sha4"));
}

/// `beforeCommit` can be null when GitHub omits it. The event must
/// still be returned (with `before_commit_oid = None`) so the caller
/// can decide how to handle it.
#[test]
fn parse_dequeue_event_nodes_handles_null_before_commit() {
    let nodes = serde_json::json!([
        {"reason": "failed_checks", "beforeCommit": null}
    ]);
    let events = parse_dequeue_event_nodes(nodes.as_array().unwrap());
    assert_eq!(events.len(), 1, "null beforeCommit must not drop the event");
    assert!(events[0].before_commit_oid.is_none());
    assert!(events[0].pr_head_oid.is_none());
}

/// The parser snapshots the head at each dequeue rather than applying a
/// later force-push retroactively to an older queue failure.
#[test]
fn parse_dequeue_event_nodes_attributes_each_event_to_its_contemporaneous_head() {
    let nodes = serde_json::json!([
        {"__typename": "PullRequestCommit", "commit": {"oid": "head-before"}},
        {"__typename": "RemovedFromMergeQueueEvent", "reason": "failed_checks", "beforeCommit": {"oid": "queue-1"}},
        {"__typename": "HeadRefForcePushedEvent", "afterCommit": {"oid": "head-after"}},
        {"__typename": "RemovedFromMergeQueueEvent", "reason": "failed_checks", "beforeCommit": {"oid": "queue-2"}}
    ]);
    let events = parse_dequeue_event_nodes(nodes.as_array().unwrap());
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].pr_head_oid.as_deref(), Some("head-before"));
    assert_eq!(events[1].pr_head_oid.as_deref(), Some("head-after"));
}

/// An empty nodes array returns an empty vec without panicking.
#[test]
fn parse_dequeue_event_nodes_empty_nodes() {
    let nodes = serde_json::json!([]);
    assert!(parse_dequeue_event_nodes(nodes.as_array().unwrap()).is_empty());
}

// ----- fetch_merge_queue_dequeue_events_batch's query/response plumbing -----
//
// The batch fetcher reuses `build_batch_query` / `walk_batch_response`
// (already covered by the PR-probe batching tests above) with
// `DEQUEUE_EVENTS_FIELDS` as the selection set — these tests pin that
// the fields constant produces the expected query shape and that a
// batched response walks back out to the right per-URL node.

#[test]
fn build_batch_query_with_dequeue_events_fields_requests_timeline_items() {
    let urls = vec!["https://github.com/acme/widgets/pull/1".to_owned()];
    let mut parsed: HashMap<String, (String, String, u64)> = HashMap::new();
    parsed.insert(urls[0].clone(), ("acme".to_owned(), "widgets".to_owned(), 1));

    let (query, alias_map) = build_batch_query(&urls, &parsed, DEQUEUE_EVENTS_FIELDS);

    assert_eq!(alias_map.len(), 1);
    assert!(
        query.contains(boss_gh_telemetry::RATE_LIMIT_SELECTION),
        "quota reading must ride along for free — and must be the FULL block, \
         since `cost` is what attributes the spend to this query rather than \
         leaving it inferable from the gap between two `remaining` readings"
    );
    assert!(query.contains("REMOVED_FROM_MERGE_QUEUE_EVENT"));
    assert!(query.contains("createdAt"));
    assert!(query.contains("PULL_REQUEST_COMMIT"));
    assert!(query.contains("HEAD_REF_FORCE_PUSHED_EVENT"));
    assert!(
        query.contains("state mergedAt closedAt mergeable mergeStateStatus"),
        "the queue-exit read must carry the PR lifecycle state"
    );
    assert!(
        query.contains("mergeCommit { oid }"),
        "the queue-exit read must carry merge-commit evidence"
    );
    assert!(
        query.contains("baseRefName") && query.contains("repository { defaultBranchRef { name } }"),
        "the merged transition must retain the default-branch guard's inputs"
    );
    assert!(
        !query.contains("statusCheckRollup"),
        "must not pull in the PR-probe field set"
    );
}

#[test]
fn walk_batch_response_locates_timeline_items_per_pr() {
    let alias_map: BatchAliasMap = vec![(
        "repo0".to_owned(),
        vec![("pr0".to_owned(), "https://github.com/acme/widgets/pull/1".to_owned())],
    )];
    let body = serde_json::json!({
        "data": {
            "rateLimit": { "remaining": 4321 },
            "repo0": {
                "pr0": {
                    "timelineItems": {
                        "nodes": [
                            {"__typename": "PullRequestCommit", "commit": {"oid": "head9"}},
                            {"__typename": "RemovedFromMergeQueueEvent", "reason": "failed_checks", "beforeCommit": {"oid": "sha9"}}
                        ]
                    }
                }
            }
        }
    });
    let walked = walk_batch_response(&body, &alias_map);
    assert_eq!(walked.len(), 1);
    let (_, node) = &walked[0];
    let nodes = node.unwrap()["timelineItems"]["nodes"].as_array().cloned().unwrap();
    let events = parse_dequeue_event_nodes(&nodes);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].pr_head_oid.as_deref(), Some("head9"));
    assert_eq!(events[0].before_commit_oid.as_deref(), Some("sha9"));
}

/// GitHub's squash-mode queue commit is ancestry-diverged from the PR head
/// even when it tested that exact head. An unchanged PR-head probe must keep
/// the queue remediation active and must not let the green PR rollup rewrite
/// the work item's combined CI state to success.
#[tokio::test]
async fn unchanged_pr_head_keeps_queue_failure_active_and_visible() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2692";
    let (product_id, chore) = make_chore_in_review(&db, "C-queue-squash", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "pr-head-under-test",
            "synthetic-squash-commit",
            None,
            &[RequiredCheckFailure {
                job_key: None,
                name: "buildkite/checks".to_owned(),
                conclusion: "FAILURE".to_owned(),
                target_url: "https://buildkite.com/foo/bar/builds/1".to_owned(),
                provider: CiProvider::Buildkite,
                provider_job_id: None,
            }],
        )
        .await
    );

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base-head",
        "pr-head-under-test",
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let active = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("unchanged PR head must keep the queue failure active");
    assert_eq!(active.head_sha_at_trigger, "mq:pr-head-under-test");
    assert_eq!(active.before_commit_sha.as_deref(), Some("synthetic-squash-commit"));
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(task.status, TaskStatus::InReview);
            assert_eq!(task.ci_required_state.as_deref(), Some("fail"));
        }
        other => panic!("expected chore, got {other:?}"),
    }
}

/// Pre-transition rows stored the synthetic queue SHA in both
/// `head_sha_at_trigger` and `before_commit_sha`. While a linked revision is
/// still live, the reaper must fail closed (keep the attempt pending) even
/// when the current PR head differs — do not re-mint mid-fix.
#[tokio::test]
async fn legacy_queue_attempt_with_live_revision_stays_pending_when_head_advances() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/legacy-reaper";
    let (product_id, chore) = make_chore_in_review(&db, "C-legacy-reaper", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "original-pr-head",
            "synthetic-legacy-sha",
            None,
            &[],
        )
        .await
    );
    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("rebounce attempt");
    assert!(
        attempt.revision_task_id.is_some(),
        "detection must link a live fix revision"
    );
    // Rewrite to the pre-transition shape: synthetic SHA in both columns.
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE ci_remediations
            SET head_sha_at_trigger = 'synthetic-legacy-sha',
                before_commit_sha = 'synthetic-legacy-sha'
          WHERE id = ?1",
        rusqlite::params![&attempt.id],
    )
    .unwrap();

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base-head",
        "advanced-pr-head",
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let still = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("legacy attempt with live revision must stay pending (fail-closed)");
    assert_eq!(still.id, attempt.id);
    assert_eq!(still.status, "pending");
    assert_eq!(still.head_sha_at_trigger, "synthetic-legacy-sha");
}

/// A legacy synthetic-key row must retire after its linked fix revision
/// reaches `in_review`, the normal concluded state while the parent PR stays
/// open. Retiring releases the synthetic failure pin back to the clean
/// PR-head rollup.
#[tokio::test]
async fn legacy_queue_attempt_with_concluded_revision_retires_and_unpins() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/legacy-concluded";
    let (product_id, chore) = make_chore_in_review(&db, "C-legacy-concluded", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };
    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "original-pr-head",
            "synthetic-legacy-sha",
            None,
            &[],
        )
        .await
    );
    let attempt = db
        .active_ci_remediation_for_work_item(&chore)
        .unwrap()
        .expect("rebounce attempt");
    let revision_id = attempt.revision_task_id.as_deref().expect("linked revision");
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE ci_remediations
            SET head_sha_at_trigger = 'synthetic-legacy-sha',
                before_commit_sha = 'synthetic-legacy-sha'
          WHERE id = ?1",
        rusqlite::params![&attempt.id],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
        rusqlite::params![revision_id],
    )
    .unwrap();

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base-head",
        "current-pr-head",
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let attempts = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert!(attempts.iter().any(|row| {
        row.id == attempt.id
            && row.status == "abandoned"
            && row.failure_reason.as_deref() == Some("merge_queue_trigger_superseded")
    }));
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.ci_required_state.as_deref(), Some("success")),
        other => panic!("expected chore, got {other:?}"),
    }
}

/// The raw PR-head UNIQUE key is shared with ordinary branch-CI attempts.
/// Rebounces namespace their key so both failure surfaces can be recorded.
#[tokio::test]
async fn rebounce_at_a_head_with_branch_ci_remediation_still_mints_attempt() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/rebounce-collision";
    let (product_id, chore) = make_chore_in_review(&db, "C-rebounce-collision", pr);
    db.insert_ci_remediation(crate::work::CiRemediationInsertInput {
        product_id: product_id.clone(),
        work_item_id: chore.clone(),
        pr_url: pr.to_owned(),
        pr_number: 1,
        head_branch: "feature".to_owned(),
        head_sha_at_trigger: "shared-pr-head".to_owned(),
        attempt_kind: "fix".to_owned(),
        consumes_budget: 1,
        failed_checks: "[]".to_owned(),
        failure_kind: "pr_branch_ci".to_owned(),
        before_commit_sha: None,
    })
    .unwrap()
    .expect("branch CI remediation");
    assert!(
        !db.ci_remediation_exists_for_merge_queue_episode(&chore, "shared-pr-head", "synthetic-queue-sha",)
            .unwrap()
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };
    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "shared-pr-head",
            "synthetic-queue-sha",
            None,
            &[],
        )
        .await
    );
    let attempts = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert!(attempts.iter().any(|row| {
        row.failure_kind.as_deref() == Some("merge_queue_rebounce") && row.head_sha_at_trigger == "mq:shared-pr-head"
    }));
}

/// Superseded events must not consume a remediation attempt. A same-head
/// event passes the gate and is then able to mint its rebounce attempt.
#[tokio::test]
async fn dequeue_event_head_gate_skips_superseded_and_admits_current_head() {
    let stale = MergeQueueDequeueEvent {
        queue_base_oid: None,
        reason: "failed_checks".to_owned(),
        created_at: Some("2026-01-01T00:00:00Z".to_owned()),
        pr_head_oid: Some("head-1".to_owned()),
        before_commit_oid: Some("queue-1".to_owned()),
    };
    assert!(!dequeue_event_is_for_current_pr_head(&stale, Some("head-2")));

    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/current-head-gate";
    let (product_id, chore) = make_chore_in_review(&db, "C-current-head-gate", pr);
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
    // Mirror the preceding poll pass, which records the live PR head before
    // the rebounce pass consumes timeline events.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = 'head-2' WHERE id = ?1",
            rusqlite::params![&chore],
        )
        .unwrap();
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id: product_id.clone(),
        pr_url: pr.to_owned(),
    };
    let mut stale_events = HashMap::new();
    stale_events.insert(pr.to_owned(), vec![stale.clone()]);
    let mut outcome = SweepOutcome::default();
    check_merge_queue_rebounce(
        &db,
        crate::queue_ci_contract::test_context(publisher.as_ref()),
        &candidate,
        &stale_events,
        &mut outcome,
    )
    .await;
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 0);
    let current = MergeQueueDequeueEvent {
        queue_base_oid: None,
        pr_head_oid: Some("head-2".to_owned()),
        ..stale
    };
    assert!(dequeue_event_is_for_current_pr_head(&current, Some("head-2")));
    let mut current_events = HashMap::new();
    current_events.insert(pr.to_owned(), vec![current]);
    check_merge_queue_rebounce(
        &db,
        crate::queue_ci_contract::test_context(publisher.as_ref()),
        &candidate,
        &current_events,
        &mut outcome,
    )
    .await;
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
}

/// Empty `failed_checks = "[]"` is an explicitly reachable insert state for
/// rebounce (confirmed failed_checks ejection with no check-run enrichment).
/// The pin path must surface a generic merge-queue failure blob, not `[]`.
#[tokio::test]
async fn queue_failure_detail_falls_back_when_failed_checks_empty() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/empty-checks";
    let (product_id, chore) = make_chore_in_review(&db, "C-empty-checks", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "pr-head-empty-checks",
            "synthetic-empty-checks",
            None,
            &[], // lands failed_checks = "[]"
        )
        .await
    );

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base-head",
        "pr-head-empty-checks",
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(task.ci_required_state.as_deref(), Some("fail"));
            let detail = task
                .ci_required_detail
                .as_deref()
                .expect("queue failure must write ci_required_detail");
            let parsed: serde_json::Value = serde_json::from_str(detail).expect("valid JSON");
            assert_eq!(
                parsed,
                serde_json::json!([{"name": "merge queue", "conclusion": "FAILURE"}]),
                "empty failed_checks must fall back to the generic merge-queue blob"
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }
}

/// When a queue attempt retires after a head advance and the new head's PR
/// rollup is clean, `ci_required_state` must un-pin from `fail` back to the
/// rollup value (success) — the operator-visible half of the pin.
#[tokio::test]
async fn advanced_pr_head_with_clean_rollup_unpins_ci_required_state() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/2650-unpin";
    let (product_id, chore) = make_chore_in_review(&db, "C-queue-unpin", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "original-pr-head",
            "synthetic-queue-commit",
            None,
            &[RequiredCheckFailure {
                job_key: None,
                name: "ci/test".to_owned(),
                conclusion: "FAILURE".to_owned(),
                target_url: "https://buildkite.com/foo/bar/builds/1".to_owned(),
                provider: CiProvider::Buildkite,
                provider_job_id: Some("job-old".to_owned()),
            }],
        )
        .await
    );

    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base-head",
        "original-pr-head",
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(task.ci_required_state.as_deref(), Some("fail"));
        }
        other => panic!("expected chore, got {other:?}"),
    }

    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::clean()),
        "base-head",
        "new-pr-head",
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    let attempts = db.list_ci_remediations(None, &[], Some(&chore), None).unwrap();
    assert!(
        attempts
            .iter()
            .any(|a| a.status == "abandoned" && a.failure_reason.as_deref() == Some("merge_queue_trigger_superseded")),
        "queue attempt must be retired after head advance: {attempts:?}"
    );
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => {
            assert_eq!(
                task.ci_required_state.as_deref(),
                Some("success"),
                "retiring the queue attempt must un-pin ci_required_state to the green PR-head rollup"
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }
}

/// Dual-key episode dedup must treat a pre-transition row (synthetic SHA in
/// `head_sha_at_trigger`) as already handled for the same beforeCommit.
#[test]
fn merge_queue_episode_dedup_matches_legacy_synthetic_key() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/dedup-legacy";
    let (product_id, chore) = make_chore_in_review(&db, "C-dedup-legacy", pr);
    db.insert_ci_remediation(crate::work::CiRemediationInsertInput {
        product_id,
        work_item_id: chore.clone(),
        pr_url: pr.to_owned(),
        pr_number: 1,
        head_branch: "feature".to_owned(),
        head_sha_at_trigger: "synthetic-old-key".to_owned(),
        attempt_kind: "fix".to_owned(),
        consumes_budget: 1,
        failed_checks: "[]".to_owned(),
        failure_kind: "merge_queue_rebounce".to_owned(),
        before_commit_sha: Some("synthetic-old-key".to_owned()),
    })
    .unwrap()
    .expect("legacy row");

    assert!(
        db.ci_remediation_exists_for_merge_queue_episode(&chore, "current-pr-head", "synthetic-old-key")
            .unwrap(),
        "legacy synthetic key must match via before_commit_sha / head_sha_at_trigger"
    );
    assert!(
        !db.ci_remediation_exists_for_merge_queue_episode(&chore, "current-pr-head", "other-synthetic")
            .unwrap(),
        "unrelated synthetic must not match"
    );
}

// ----- GitHub API quota throttling -----

#[test]
fn merge_queue_state_str_maps_flags() {
    assert_eq!(merge_queue_state_str(true, false), Some("queued"));
    assert_eq!(merge_queue_state_str(true, true), Some("queued"));
    assert_eq!(merge_queue_state_str(false, true), Some("auto_merge_enabled"));
    assert_eq!(merge_queue_state_str(false, false), None);
}

#[test]
fn merge_queue_detail_json_builds_blob_when_queued_with_sub_state() {
    let probe = probe_with_queue_fields(
        true,
        Some("AWAITING_CHECKS"),
        Some(1),
        Some("2026-07-10T11:54:54Z"),
        false,
        None,
    );
    let json = merge_queue_detail_json(&probe).expect("queued with sub-state → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!({
            "source": "github",
            "position": 1,
            "state": "AWAITING_CHECKS",
            "enqueued_at": "2026-07-10T11:54:54Z",
            "section_order": 1,
            "queue_url": null,
        })
    );
}

#[test]
fn merge_queue_detail_json_none_when_neither_queued_nor_auto_merge() {
    let probe = probe_with_queue_fields(false, None, None, None, false, None);
    assert_eq!(merge_queue_detail_json(&probe), None);
}

#[test]
fn merge_queue_detail_json_uses_position_sentinel_when_queued_but_no_sub_state_reported() {
    // Degenerate case: GitHub reported a non-null mergeQueueEntry but none
    // of the sub-fields (shouldn't happen per schema, but the parser
    // degrades gracefully — `section_order` still needs a value so the
    // Merging section can place the card, so this falls back to the
    // "queued, unknown position" sentinel rather than going `None`.
    let probe = probe_with_queue_fields(true, None, None, None, false, None);
    let json = merge_queue_detail_json(&probe).expect("queued → Some, even with no sub-state");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!({
            "source": "github",
            "position": null,
            "state": null,
            "enqueued_at": null,
            "section_order": QUEUED_NO_POSITION_SECTION_ORDER,
            "queue_url": null,
        })
    );
}

#[test]
fn merge_queue_detail_json_builds_blob_when_auto_merge_enabled_not_queued() {
    let probe = probe_with_queue_fields(false, None, None, None, true, Some("2026-07-10T11:54:54Z"));
    let json = merge_queue_detail_json(&probe).expect("auto-merge armed → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!({
            "source": "github",
            "position": null,
            "state": null,
            "enqueued_at": null,
            "section_order": 1_783_684_494i64,
            "queue_url": null,
        })
    );
}

#[test]
fn github_merge_queue_url_derives_repo_queue_page() {
    assert_eq!(
        crate::merge_queue::github_merge_queue_url("https://github.com/spinyfin/mono/pull/4160", Some("main"))
            .as_deref(),
        Some("https://github.com/spinyfin/mono/queue/main"),
    );
    assert_eq!(
        crate::merge_queue::github_merge_queue_url("https://github.com/spinyfin/mono/pull/4160", Some("release/v2"))
            .as_deref(),
        Some("https://github.com/spinyfin/mono/queue/release/v2"),
    );
    assert_eq!(
        crate::merge_queue::github_merge_queue_url("https://github.com/spinyfin/mono/pull/4160", None),
        None,
    );
    assert_eq!(
        crate::merge_queue::github_merge_queue_url("https://github.com/spinyfin/mono/pull/4160", Some("")),
        None,
    );
    assert_eq!(
        crate::merge_queue::github_merge_queue_url("not-a-pr-url", Some("main")),
        None,
    );
}

#[test]
fn trunk_merge_queue_url_strips_pr_number_from_details_url() {
    assert_eq!(
        crate::merge_queue::trunk_merge_queue_url_from_details_url(
            "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e/1156"
        )
        .as_deref(),
        Some("https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e"),
    );
    assert_eq!(
        crate::merge_queue::trunk_merge_queue_url_from_details_url(
            "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e"
        )
        .as_deref(),
        Some("https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e"),
    );
    assert_eq!(
        crate::merge_queue::trunk_merge_queue_url_from_details_url("https://github.com/spinyfin/mono/runs/123"),
        None,
    );
}

#[test]
fn merge_queue_detail_json_includes_github_queue_url_when_base_branch_present() {
    let mut probe = probe_with_queue_fields(true, Some("AWAITING_CHECKS"), Some(2), None, false, None);
    probe.base_ref_name = Some("main".to_owned());
    let json = merge_queue_detail_json(&probe).expect("queued → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed["source"], serde_json::json!("github"));
    assert_eq!(
        parsed["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/main")
    );
}

#[test]
fn merge_queue_detail_json_auto_merge_enabled_falls_back_when_enabled_at_missing() {
    let probe = probe_with_queue_fields(false, None, None, None, true, None);
    let json = merge_queue_detail_json(&probe).expect("auto-merge armed → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(
        parsed["section_order"],
        serde_json::json!(MERGE_WHEN_READY_UNKNOWN_ENABLED_AT_SECTION_ORDER)
    );
}

#[test]
fn merge_queue_detail_json_queued_takes_precedence_over_auto_merge_for_section_order() {
    // A queued PR also has auto-merge armed on GitHub's side (queueing
    // requires it) — the queue position must win, not the enabledAt
    // epoch, so a queued card never sorts into the merge-when-ready
    // bucket.
    let probe = probe_with_queue_fields(true, Some("QUEUED"), Some(3), None, true, Some("2026-07-10T11:54:54Z"));
    let json = merge_queue_detail_json(&probe).expect("queued → Some");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed["section_order"], serde_json::json!(3));
}

// ── renumber_merge_queue (mono#1997: whole-queue renumbering) ──────────

/// Reproduces the reported bug directly: four members whose stored
/// `merge_queue_detail.position` is duplicated (two cards both `#2`)
/// and missing (a clock-icon-but-no-number card) because each was written in isolation by its own
/// probe. A single `renumber_merge_queue` pass must re-derive a unique,
/// contiguous `1..N` ranking across every currently queued member —
/// ordered by `enqueued_at` — and only touch (and only publish a change
/// event for) the rows whose rank actually moved.
#[tokio::test]
async fn renumber_merge_queue_repairs_duplicate_and_missing_positions() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "Renumber", Some("git@github.com:foo/bar.git"));
    let a = chore_in_review_for_product(&db, &product.id, "A", "https://github.com/foo/bar/pull/1");
    let b = chore_in_review_for_product(&db, &product.id, "B", "https://github.com/foo/bar/pull/2");
    let c = chore_in_review_for_product(&db, &product.id, "C", "https://github.com/foo/bar/pull/3");
    let d = chore_in_review_for_product(&db, &product.id, "D", "https://github.com/foo/bar/pull/4");

    seed_queued(&db, &a, Some(1), "2026-07-15T10:00:00Z", "QUEUED");
    seed_queued(&db, &b, Some(2), "2026-07-15T10:01:00Z", "QUEUED");
    // Duplicate of `b`'s position, enqueued later, failed.
    seed_queued(&db, &c, Some(2), "2026-07-15T10:02:00Z", "UNMERGEABLE");
    // Missing position entirely, enqueued last.
    seed_queued(&db, &d, None, "2026-07-15T10:03:00Z", "QUEUED");

    let publisher = RecordingPublisher::default();
    renumber_merge_queue(&db, &publisher, &product.id).await;

    let (_, a_detail) = merge_queue_columns(&db, &a);
    let (_, b_detail) = merge_queue_columns(&db, &b);
    let (_, c_detail) = merge_queue_columns(&db, &c);
    let (_, d_detail) = merge_queue_columns(&db, &d);
    assert_eq!(a_detail["position"], serde_json::json!(1));
    assert_eq!(b_detail["position"], serde_json::json!(2));
    assert_eq!(
        c_detail["position"],
        serde_json::json!(3),
        "duplicate must resolve to a unique rank"
    );
    assert_eq!(
        d_detail["position"],
        serde_json::json!(4),
        "missing position must be filled in"
    );
    // section_order mirrors position so the kanban's sort key and its
    // displayed badge never disagree.
    assert_eq!(a_detail["section_order"], serde_json::json!(1));
    assert_eq!(d_detail["section_order"], serde_json::json!(4));
    // Non-position fields survive the rewrite untouched.
    assert_eq!(c_detail["state"], serde_json::json!("UNMERGEABLE"));
    assert_eq!(c_detail["enqueued_at"], serde_json::json!("2026-07-15T10:02:00Z"));

    // Only the two rows whose rank actually moved get a change event —
    // `a` and `b` were already correct and must not be touched.
    let renumbered: Vec<String> = publisher
        .events
        .lock()
        .await
        .iter()
        .filter(|(_, _, reason)| reason == "merge_queue_renumbered")
        .map(|(_, task_id, _)| task_id.clone())
        .collect();
    assert_eq!(
        renumbered.iter().collect::<std::collections::HashSet<_>>(),
        [&c, &d].into_iter().collect::<std::collections::HashSet<_>>(),
        "only c (duplicate) and d (missing) should have been rewritten; got {renumbered:?}"
    );
}

/// Membership in the renumbered set is governed only by
/// `merge_queue_state == "queued"` — a sibling that isn't queued (e.g.
/// only Merge-When-Ready armed, or plain `in_review` with no queue
/// sub-state at all) must never be touched or counted against the
/// ranking, regardless of whatever is left in its own `merge_queue_detail`.
#[tokio::test]
async fn renumber_merge_queue_ignores_non_queued_members() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "RenumberIgnore", Some("git@github.com:foo/bar.git"));
    let queued = chore_in_review_for_product(&db, &product.id, "Queued", "https://github.com/foo/bar/pull/1");
    let armed = chore_in_review_for_product(&db, &product.id, "Armed", "https://github.com/foo/bar/pull/2");

    // Wrong position on purpose so a real rewrite is observable.
    seed_queued(&db, &queued, Some(5), "2026-07-15T10:00:00Z", "QUEUED");
    db.update_task_pr_poll_state(
        &armed,
        PrPollStateInput {
            ci_required_state: "success",
            review_required_state: "approved",
            merge_queue_state: Some("auto_merge_enabled"),
            merge_queue_detail: Some(r#"{"position":null,"state":null,"enqueued_at":null}"#),
            ..Default::default()
        },
    )
    .unwrap();
    let armed_detail_before = merge_queue_columns(&db, &armed).1;

    let publisher = RecordingPublisher::default();
    renumber_merge_queue(&db, &publisher, &product.id).await;

    let (_, queued_detail) = merge_queue_columns(&db, &queued);
    assert_eq!(
        queued_detail["position"],
        serde_json::json!(1),
        "the sole queued member must become #1"
    );
    let (armed_state, armed_detail_after) = merge_queue_columns(&db, &armed);
    assert_eq!(armed_state.as_deref(), Some("auto_merge_enabled"));
    assert_eq!(
        armed_detail_after, armed_detail_before,
        "a non-queued member's detail must be left untouched by the queued-only renumbering pass"
    );
}

/// Regression (mono#58-shown-for-4): a terminal (`done`/`archived`) task
/// that still carries `merge_queue_state = 'queued'` — an orphan left
/// behind by a terminal transition that predates clearing merge-queue
/// columns — must be excluded from `list_queued_merge_queue_members`'s
/// membership set entirely, so it can never occupy a rank and inflate
/// the live cards' positions, even before any cleanup pass has run.
#[tokio::test]
async fn renumber_merge_queue_excludes_orphaned_terminal_rows() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "RenumberOrphan", Some("git@github.com:foo/bar.git"));
    let live_a = chore_in_review_for_product(&db, &product.id, "LiveA", "https://github.com/foo/bar/pull/1");
    let live_b = chore_in_review_for_product(&db, &product.id, "LiveB", "https://github.com/foo/bar/pull/2");
    let orphan_done = chore_in_review_for_product(&db, &product.id, "OrphanDone", "https://github.com/foo/bar/pull/3");
    let orphan_archived =
        chore_in_review_for_product(&db, &product.id, "OrphanArchived", "https://github.com/foo/bar/pull/4");

    // Fifty-six-orphans-style setup: the orphans were enqueued earliest,
    // so an unguarded query would rank them #1/#2 and push the two live
    // members to #3/#4 — mirroring the reported #58-for-a-4-deep-queue bug.
    seed_queued(&db, &orphan_done, Some(1), "2026-07-15T09:00:00Z", "QUEUED");
    seed_queued(&db, &orphan_archived, Some(2), "2026-07-15T09:01:00Z", "QUEUED");
    seed_queued(&db, &live_a, Some(3), "2026-07-15T10:00:00Z", "QUEUED");
    seed_queued(&db, &live_b, Some(4), "2026-07-15T10:01:00Z", "QUEUED");

    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done' WHERE id = ?1",
            rusqlite::params![orphan_done],
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
            rusqlite::params![orphan_archived],
        )
        .unwrap();

    let publisher = RecordingPublisher::default();
    renumber_merge_queue(&db, &publisher, &product.id).await;

    let (_, live_a_detail) = merge_queue_columns(&db, &live_a);
    let (_, live_b_detail) = merge_queue_columns(&db, &live_b);
    assert_eq!(
        live_a_detail["position"],
        serde_json::json!(1),
        "the earliest-enqueued LIVE member must become #1, not #3"
    );
    assert_eq!(
        live_b_detail["position"],
        serde_json::json!(2),
        "the second live member must become #2, not #4"
    );
}

/// End-to-end regression through the real wiring: a mid-queue member
/// leaving the queue (fails, GitHub dequeues it) must immediately
/// renumber its still-queued siblings via `update_pr_poll_state` alone
/// — no separate call to `renumber_merge_queue` — reproducing the
/// acceptance scenario (queue of 3+, cause a mid-queue member to
/// fail/leave, remaining cards get unique positions).
#[tokio::test]
async fn mid_queue_member_leaving_renumbers_remaining_siblings_via_update_pr_poll_state() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "RenumberWiring", Some("git@github.com:foo/bar.git"));
    let first_member =
        chore_in_review_for_product(&db, &product.id, "first-member", "https://github.com/foo/bar/pull/1");
    let departing_member = chore_in_review_for_product(
        &db,
        &product.id,
        "departing-member",
        "https://github.com/foo/bar/pull/2",
    );
    let trailing_member =
        chore_in_review_for_product(&db, &product.id, "trailing-member", "https://github.com/foo/bar/pull/3");

    seed_queued(&db, &first_member, Some(1), "2026-07-15T10:00:00Z", "MERGEABLE");
    seed_queued(&db, &departing_member, Some(2), "2026-07-15T10:01:00Z", "MERGEABLE");
    seed_queued(&db, &trailing_member, Some(3), "2026-07-15T10:02:00Z", "MERGEABLE");

    let publisher = RecordingPublisher::default();
    // departing member fails and GitHub dequeues it: still an open, clean-enough PR,
    // but `in_merge_queue` flips false.
    let left_queue_probe = probe_with_queue_fields(false, None, None, None, false, None);
    let candidate = PendingMergeCheck {
        work_item_id: departing_member.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/2".to_owned(),
    };
    update_pr_poll_state(&db, &publisher, &candidate, &left_queue_probe, None, "test").await;

    let (departing_state, departing_detail) = merge_queue_columns(&db, &departing_member);
    assert!(
        departing_state.is_none(),
        "departing member must leave the queued set once it's dequeued"
    );
    assert_eq!(departing_detail, serde_json::Value::Null);

    let (_, first_detail) = merge_queue_columns(&db, &first_member);
    let (_, trailing_detail) = merge_queue_columns(&db, &trailing_member);
    assert_eq!(
        first_detail["position"],
        serde_json::json!(1),
        "first member was already correct and stays #1"
    );
    assert_eq!(
        trailing_detail["position"],
        serde_json::json!(2),
        "trailing member must shift down to #2 once departing member leaves — no gap, no stale #3"
    );

    let renumbered: std::collections::HashSet<String> = publisher
        .events
        .lock()
        .await
        .iter()
        .filter(|(_, _, reason)| reason == "merge_queue_renumbered")
        .map(|(_, task_id, _)| task_id.clone())
        .collect();
    assert!(
        renumbered.contains(&trailing_member),
        "trailing member's position change must be broadcast so its card refreshes; events={renumbered:?}"
    );
    assert!(
        !renumbered.contains(&first_member),
        "first member's position didn't change and must not generate a redundant event"
    );
}

/// Regression (mono#2023): GitHub keeps auto-merge armed while
/// required checks are red, so a naive write of the raw probe would
/// leave `merge_queue_state = Some("auto_merge_enabled")` right next to
/// `ci_required_state = "fail"` — stranding the card in the macOS
/// kanban's Merging section with a contradictory red-CI chip. The row
/// poll must demote `merge_queue_state`/`merge_queue_detail` to `None`
/// whenever it observes failing required CI, even though GitHub's own
/// probe still reports auto-merge armed.
#[tokio::test]
async fn update_pr_poll_state_demotes_merging_when_required_ci_fails() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "CiDemote", Some("git@github.com:foo/bar.git"));
    let t = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/1");

    let mut probe = probe_with_queue_fields(false, None, None, None, true, Some("2026-07-10T11:54:54Z"));
    probe.state = PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![failure("ci/test", "FAILURE")]));
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/1".to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert!(
        state.is_none(),
        "merge_queue_state must be demoted to None while required CI is failing, even though GitHub auto-merge is still armed"
    );
    assert_eq!(detail, serde_json::Value::Null);

    let conn = db.connect().unwrap();
    let ci_required_state: Option<String> = conn
        .query_row(
            "SELECT ci_required_state FROM tasks WHERE id = ?1",
            rusqlite::params![t],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        ci_required_state.as_deref(),
        Some("fail"),
        "ci_required_state must still be stamped normally — only the lane signal is demoted"
    );
}

/// Companion to the demotion regression above: once required CI recovers
/// to success on a later poll, the card must return to Merging on its
/// own — no separate re-arm path — because the demotion only ever
/// overrode the derived value each poll, never GitHub's own arming.
#[tokio::test]
async fn update_pr_poll_state_restores_merging_once_ci_recovers() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "CiRestore", Some("git@github.com:foo/bar.git"));
    let t = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/1");
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/1".to_owned(),
    };
    let publisher = RecordingPublisher::default();

    let mut failing_probe = probe_with_queue_fields(false, None, None, None, true, Some("2026-07-10T11:54:54Z"));
    failing_probe.state = PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![failure("ci/test", "FAILURE")]));
    update_pr_poll_state(&db, &publisher, &candidate, &failing_probe, None, "test").await;
    let (demoted_state, _) = merge_queue_columns(&db, &t);
    assert!(
        demoted_state.is_none(),
        "sanity: card must be demoted while CI is failing"
    );

    // GitHub auto-merge is still armed on the next poll — same probe
    // flags — but required CI now reads clean.
    let recovered_probe = probe_with_queue_fields(false, None, None, None, true, Some("2026-07-10T11:54:54Z"));
    update_pr_poll_state(&db, &publisher, &candidate, &recovered_probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert_eq!(
        state.as_deref(),
        Some("auto_merge_enabled"),
        "card must return to Merging once CI recovers, with no separate re-arm path"
    );
    assert_eq!(detail["section_order"], serde_json::json!(1_783_684_494i64));
}

/// Companion to the demotion regression above, scoped to the `"queued"`
/// bucket: `renumber_merge_queue`'s doc comment (below) promises that
/// membership is governed *only* by `merge_queue_state == "queued"` and
/// that a queued-but-failing member keeps its position — its number must
/// never race between "kept" and "excluded" mid-transition. A PR that is
/// genuinely enqueued in GitHub's merge queue can read a failing
/// required check on its own head (GitHub runs required checks against
/// the merge-queue branch), so the CI-fail override introduced above
/// must NOT touch a `"queued"` row — only `"auto_merge_enabled"`.
#[tokio::test]
async fn update_pr_poll_state_leaves_queued_row_untouched_when_required_ci_fails() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "CiQueuedDemote", Some("git@github.com:foo/bar.git"));
    let t = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/1");

    let mut probe = probe_with_queue_fields(
        true,
        Some("UNMERGEABLE"),
        Some(2),
        Some("2026-07-10T11:54:54Z"),
        false,
        None,
    );
    probe.state = PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![failure("ci/test", "FAILURE")]));
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/1".to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert_eq!(
        state.as_deref(),
        Some("queued"),
        "a queued row must keep its position through a failing required check — only the \
             auto_merge_enabled bucket is demoted, per renumber_merge_queue's invariant"
    );
    // `renumber_merge_queue` re-derives rank across the whole product's
    // queued set (mono#1997), so the sole queued row here renumbers to
    // position 1 regardless of GitHub's raw position — what matters for
    // this regression is that the row stayed `"queued"` at all rather
    // than being demoted to `None`.
    assert_eq!(detail["position"], serde_json::json!(1));
    assert_eq!(detail["state"], serde_json::json!("UNMERGEABLE"));

    let conn = db.connect().unwrap();
    let ci_required_state: Option<String> = conn
        .query_row(
            "SELECT ci_required_state FROM tasks WHERE id = ?1",
            rusqlite::params![t],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        ci_required_state.as_deref(),
        Some("fail"),
        "ci_required_state must still be stamped normally"
    );
}

/// Regression: a `trunk_queue`-mechanism task's `merge_queue_state`
/// column is owned by `app::review::handle_trunk_queue_merge`'s
/// optimistic write after a successful Trunk submit, not by this
/// GitHub-facing poller. GitHub always reports
/// `in_merge_queue=false`/`auto_merge_enabled=false` for such a task
/// (it never actually enters GitHub's native queue), so without the
/// `preserve_merge_queue_state` gate every sweep would immediately wipe
/// the optimistic `"queued"` write back to `None` — bouncing the card
/// out of the Merging lane within one poll interval.
#[tokio::test]
async fn update_pr_poll_state_preserves_trunk_owned_merge_queue_state() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkPreserve", Some("git@github.com:foo/bar.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let t = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/1");

    let detail = serde_json::json!({"source": "trunk", "state": "pending"}).to_string();
    db.set_task_merge_queue_state(&t, Some("queued"), Some(&detail))
        .unwrap();

    // A GitHub probe for a trunk_queue task's PR always reads
    // "not in GitHub's native queue, auto-merge not armed" — this is
    // the shape a real sweep would observe.
    let probe = probe_with_queue_fields(false, None, None, None, false, None);
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/1".to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, stored_detail) = merge_queue_columns(&db, &t);
    assert_eq!(
        state.as_deref(),
        Some("queued"),
        "a trunk_queue task's optimistic merge_queue_state must survive a GitHub-facing poll sweep"
    );
    assert_eq!(
        stored_detail["source"],
        serde_json::json!("trunk"),
        "the trunk-owned detail blob must not be overwritten by the GitHub probe's (empty) detail"
    );

    // No whole-queue renumbering pass for a trunk_queue product either
    // — that's a GitHub-native-queue concept and does not apply here.
    let renumbered = publisher
        .events
        .lock()
        .await
        .iter()
        .any(|(_, _, reason)| reason == "merge_queue_renumbered");
    assert!(
        !renumbered,
        "a trunk_queue product's rows must never go through GitHub-native queue renumbering"
    );
}

/// Regression: GitHub can answer the first targeted poll after a successful
/// `gh pr merge --auto --squash` before either `mergeQueueEntry` or
/// `autoMergeRequest` has materialized. The durable per-row intent must keep
/// the card in Merging through that empty observation.
#[tokio::test]
async fn update_pr_poll_state_preserves_github_intent_through_empty_first_probe() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubIntentPreserve", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/1");
    let detail = serde_json::json!({
        "position": null,
        "state": null,
        "enqueued_at": null,
        "section_order": QUEUED_NO_POSITION_SECTION_ORDER,
    })
    .to_string();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url("https://github.com/foo/bar/pull/1")
            .head_sha("head-1")
            .build(),
        &detail,
    )
    .unwrap();

    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/1".to_owned(),
    };
    let publisher = RecordingPublisher::default();
    let mut empty_probe = probe_with_queue_fields(false, None, None, None, false, None);
    empty_probe.head_ref_oid = Some("head-1".to_owned());
    update_pr_poll_state(&db, &publisher, &candidate, &empty_probe, None, "test").await;

    let (state, stored_detail) = merge_queue_columns(&db, &task);
    assert_eq!(state.as_deref(), Some("queued"));
    assert_eq!(
        stored_detail["section_order"],
        serde_json::json!(QUEUED_NO_POSITION_SECTION_ORDER)
    );
    assert!(
        db.get_active_github_merge_intent(&task, &candidate.pr_url)
            .unwrap()
            .is_some(),
        "an empty observation is not a dequeue"
    );
}

/// A timeline dequeue for the submitted head is the affirmative evidence the
/// empty-probe guard needs before it returns the card to Review.
#[tokio::test]
async fn observed_github_dequeue_retires_intent_and_clears_merging() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubIntentDequeue", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/2");
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url("https://github.com/foo/bar/pull/2")
            .head_sha("head-2")
            .build(),
        "{}",
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/2".to_owned(),
    };
    // The intent row was just stamped with the live clock, and the retire
    // predicate is `intent.created_at < event.created_at`, so the dequeue
    // event must be later than *now* at runtime — a fixed future literal
    // would silently flip this test on the day it passed.
    let event_created_at = chrono::DateTime::from_timestamp(boss_engine_utils::epoch_time::now_epoch_secs() + 3600, 0)
        .unwrap()
        .to_rfc3339();
    let mut events = HashMap::new();
    events.insert(
        candidate.pr_url.clone(),
        vec![MergeQueueDequeueEvent {
            queue_base_oid: None,
            reason: "manual_removal".to_owned(),
            created_at: Some(event_created_at),
            pr_head_oid: Some("head-2".to_owned()),
            before_commit_oid: None,
        }],
    );
    let publisher = RecordingPublisher::default();
    clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;

    let (state, detail) = merge_queue_columns(&db, &task);
    assert!(state.is_none());
    assert_eq!(detail, serde_json::Value::Null);
    assert!(
        db.get_active_github_merge_intent(&task, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
    assert!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .any(|(_, item_id, reason)| item_id == &task && reason == "github_merge_intent_dequeued"),
        "the authoritative dequeue must notify the push-only app"
    );
}

/// A PR queued through GitHub itself, with no Boss standing merge request,
/// still shows a queue-rejection badge when GitHub evicts it for a merge
/// conflict, and a later GitHub resubmit clears that badge.
#[tokio::test]
async fn github_originated_conflict_eviction_badges_the_card_without_a_merge_intent() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubOriginEvict", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/8";
    let task = chore_in_review_for_product(&db, &product.id, "T", pr_url);
    db.update_task_pr_poll_state(
        &task,
        crate::work::PrPollStateInput {
            caller: "github_origin_evict_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some("head-8"),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url(pr_url)
            .head_sha("head-8")
            .build(),
        "{}",
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE github_merge_intents SET created_at = '100' WHERE work_item_id = ?1",
            [&task],
        )
        .unwrap();
    assert!(
        db.active_merge_intent(&task, pr_url).unwrap().is_none(),
        "this path is a GitHub-originated submission with no Boss merge request"
    );

    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let event_created_at = chrono::DateTime::from_timestamp(200, 0).unwrap().to_rfc3339();
    let events = HashMap::from([(
        pr_url.to_owned(),
        vec![MergeQueueDequeueEvent {
            queue_base_oid: None,
            reason: "MERGE_CONFLICT".to_owned(),
            created_at: Some(event_created_at),
            pr_head_oid: Some("head-8".to_owned()),
            before_commit_oid: None,
        }],
    )]);
    let publisher = RecordingPublisher::default();
    clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;

    match db.get_work_item(&task).unwrap() {
        crate::work::WorkItem::Task(card) | crate::work::WorkItem::Chore(card) => {
            assert_eq!(
                card.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
                Some(boss_protocol::MERGE_BLOCKING_KIND_QUEUE_REJECTED_CONFLICT)
            );
            assert!(card.merge_intent.is_none());
        }
        other => panic!("expected a chore, got {other:?}"),
    }

    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url(pr_url)
            .head_sha("head-9")
            .build(),
        "{}",
    )
    .unwrap();
    match db.get_work_item(&task).unwrap() {
        crate::work::WorkItem::Task(card) | crate::work::WorkItem::Chore(card) => {
            assert_eq!(
                card.merge_blocking_state, None,
                "a newer GitHub submission clears the eviction"
            );
        }
        other => panic!("expected a chore, got {other:?}"),
    }
}

/// The submission ends with the dequeue; whether the person's request behind
/// it ends too depends on why the PR left. Failed checks are the engine's to
/// fix, so the request stands. A removal nobody asked the engine to undo
/// ends it and tells the app, even when the Merging lane was already clear.
#[tokio::test]
async fn observed_github_dequeue_keeps_or_ends_the_standing_merge_request_by_reason() {
    for (recorded_submission, stored_head) in [
        (true, Some("head-5")),
        (true, Some("head-6")),
        (true, None),
        (false, Some("head-5")),
    ] {
        for (reason, stands) in [("FAILED_CHECKS", true), ("manual_removal", false)] {
            let (_dir, db) = open_db();
            let product =
                create_test_product_with_repo(&db, "StandingRequestDequeue", Some("git@github.com:foo/bar.git"));
            let pr_url = "https://github.com/foo/bar/pull/5";
            let task = chore_in_review_for_product(&db, &product.id, "T", pr_url);
            if recorded_submission {
                db.record_github_merge_intent(
                    crate::work::GithubMergeIntentInsertInput::builder()
                        .work_item_id(task.clone())
                        .pr_url(pr_url)
                        .head_sha("head-5")
                        .build(),
                    "{}",
                )
                .unwrap();
            }
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
                    rusqlite::params![task, stored_head],
                )
                .unwrap();
            let approved = if recorded_submission {
                "head-5"
            } else {
                "head-before-fix"
            };
            let requested = db.record_merge_intent(&task, pr_url, Some(approved)).unwrap();
            // The lane was already demoted, as under a red auto-merge.
            db.set_task_merge_queue_state(&task, None, None).unwrap();
            let candidate = PendingMergeCheck {
                work_item_id: task.clone(),
                product_id: product.id.clone(),
                pr_url: pr_url.to_owned(),
            };
            let event_created_at =
                chrono::DateTime::from_timestamp(boss_engine_utils::epoch_time::now_epoch_secs() + 3600, 0)
                    .unwrap()
                    .to_rfc3339();
            let mut events = HashMap::new();
            events.insert(
                candidate.pr_url.clone(),
                vec![MergeQueueDequeueEvent {
                    queue_base_oid: None,
                    reason: reason.to_owned(),
                    created_at: Some(event_created_at),
                    pr_head_oid: Some("head-5".to_owned()),
                    before_commit_oid: None,
                }],
            );
            let publisher = RecordingPublisher::default();
            clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;

            assert!(
                db.get_active_github_merge_intent(&task, pr_url).unwrap().is_none(),
                "{reason}: the submission is retired either way"
            );
            let standing = db.active_merge_intent(&task, pr_url).unwrap();
            assert_eq!(
                standing.map(|intent| intent.id),
                stands.then(|| requested.id.clone()),
                "{reason}"
            );
            let notified = publisher
                .events
                .lock()
                .await
                .iter()
                .any(|(_, item_id, _)| item_id == &task);
            assert_eq!(
                notified,
                recorded_submission || !stands,
                "{reason}: retirement or withdrawal notifies the card"
            );
            if stands {
                assert!(
                    db.merge_intent_remediation(&requested).unwrap().fix_owed,
                    "a CI fix is owed for the failed checks"
                );
            }
        }
    }
}

#[tokio::test]
async fn batched_dequeues_preserve_withdrawal_before_same_head_rebounce_and_replay() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "BatchedDequeue", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/5";
    let task = chore_in_review_for_product(&db, &product.id, "Withdrawal", pr_url);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'head-5' WHERE id = ?1", [&task])
        .unwrap();
    let request = db.record_merge_intent(&task, pr_url, Some("head-5")).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = '10' WHERE id = ?1",
            [&request.id],
        )
        .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    // Supply newest first: processing must follow event time.
    let events = HashMap::from([(
        pr_url.to_owned(),
        [(30, "failed_checks"), (20, "manual_removal")]
            .into_iter()
            .map(|(time, reason)| MergeQueueDequeueEvent {
                queue_base_oid: None,
                reason: reason.to_owned(),
                created_at: Some(chrono::DateTime::from_timestamp(time, 0).unwrap().to_rfc3339()),
                pr_head_oid: Some("head-5".to_owned()),
                before_commit_oid: None,
            })
            .collect(),
    )]);
    let publisher = RecordingPublisher::default();
    for _ in 0..2 {
        clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;
        assert!(db.active_merge_intent(&task, pr_url).unwrap().is_none());
        let reason: String = db
            .connect()
            .unwrap()
            .query_row("SELECT reason FROM merge_intents WHERE id = ?1", [&request.id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(reason, "removed_from_merge_queue");
    }
    assert_eq!(
        publisher.events.lock().await.len(),
        1,
        "replay must not publish another withdrawal"
    );
}

/// A historical dequeue at the same head must not retire a newly recorded
/// intent when GitHub returns both attempts in its bounded timeline window.
#[tokio::test]
async fn historical_github_dequeue_does_not_retire_newer_intent() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubIntentStaleDequeue", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/3");
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url("https://github.com/foo/bar/pull/3")
            .head_sha("head-3")
            .build(),
        "{}",
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/3".to_owned(),
    };
    let mut events = HashMap::new();
    events.insert(
        candidate.pr_url.clone(),
        vec![MergeQueueDequeueEvent {
            queue_base_oid: None,
            reason: "manual_removal".to_owned(),
            created_at: Some("1970-01-01T00:00:00Z".to_owned()),
            pr_head_oid: Some("head-3".to_owned()),
            before_commit_oid: None,
        }],
    );
    let publisher = RecordingPublisher::default();
    clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;

    assert!(
        db.get_active_github_merge_intent(&task, &candidate.pr_url)
            .unwrap()
            .is_some()
    );
    assert_eq!(merge_queue_columns(&db, &task).0.as_deref(), Some("queued"));
}

/// A merge request is pinned to its observed head, so a later head must
/// retire the intent and allow an empty lifecycle probe to clear the lane.
#[tokio::test]
async fn update_pr_poll_state_retires_github_intent_when_head_advances() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubIntentHeadAdvance", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/4");
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url("https://github.com/foo/bar/pull/4")
            .head_sha("head-4")
            .build(),
        "{}",
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/4".to_owned(),
    };
    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.head_ref_oid = Some("head-5".to_owned());
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    assert!(
        db.get_active_github_merge_intent(&task, &candidate.pr_url)
            .unwrap()
            .is_none()
    );
    assert!(merge_queue_columns(&db, &task).0.is_none());
}

/// An empty probe that omits `headRefOid` is unevaluable, not a head
/// advance. Retiring on that absence would bounce Merging permanently.
#[tokio::test]
async fn update_pr_poll_state_preserves_github_intent_when_probe_head_is_missing() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubIntentMissingHead", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/6");
    let detail = serde_json::json!({
        "position": null,
        "state": null,
        "enqueued_at": null,
        "section_order": QUEUED_NO_POSITION_SECTION_ORDER,
    })
    .to_string();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url("https://github.com/foo/bar/pull/6")
            .head_sha("head-6")
            .build(),
        &detail,
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/6".to_owned(),
    };
    let probe = probe_with_queue_fields(false, None, None, None, false, None);
    assert!(probe.head_ref_oid.is_none());
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    assert!(
        db.get_active_github_merge_intent(&task, &candidate.pr_url)
            .unwrap()
            .is_some(),
        "a missing head is not evidence the submitted head departed"
    );
    assert_eq!(merge_queue_columns(&db, &task).0.as_deref(), Some("queued"));
}

/// Red CI on an empty probe must not clear a live intent's queued lane, and
/// a later green empty probe must restore `'queued'` if a prior write
/// already punched a hole.
#[tokio::test]
async fn update_pr_poll_state_keeps_github_intent_queued_through_ci_fail_and_recovers() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "GitHubIntentCiFail", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/7");
    let detail = serde_json::json!({
        "position": null,
        "state": null,
        "enqueued_at": null,
        "section_order": QUEUED_NO_POSITION_SECTION_ORDER,
    })
    .to_string();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.clone())
            .pr_url("https://github.com/foo/bar/pull/7")
            .head_sha("head-7")
            .build(),
        &detail,
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/7".to_owned(),
    };
    let publisher = RecordingPublisher::default();

    let mut failing_probe = probe_with_queue_fields(false, None, None, None, false, None);
    failing_probe.head_ref_oid = Some("head-7".to_owned());
    failing_probe.state = PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![failure("ci/test", "FAILURE")]));
    update_pr_poll_state(&db, &publisher, &candidate, &failing_probe, None, "test").await;
    assert_eq!(
        merge_queue_columns(&db, &task).0.as_deref(),
        Some("queued"),
        "a live intent's queued projection must survive red CI on an empty probe"
    );
    assert!(
        db.get_active_github_merge_intent(&task, &candidate.pr_url)
            .unwrap()
            .is_some()
    );

    db.set_task_merge_queue_state(&task, None, None).unwrap();
    assert!(merge_queue_columns(&db, &task).0.is_none());

    let mut recovered_probe = probe_with_queue_fields(false, None, None, None, false, None);
    recovered_probe.head_ref_oid = Some("head-7".to_owned());
    update_pr_poll_state(&db, &publisher, &candidate, &recovered_probe, None, "test").await;
    assert_eq!(
        merge_queue_columns(&db, &task).0.as_deref(),
        Some("queued"),
        "a still-live intent must re-assert queued after a prior destructive clear"
    );
    assert!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .any(|(_, item_id, reason)| item_id == &task && reason == "merge_queue_lane_reasserted"),
        "re-asserting the Merging lane must notify the board"
    );
}

/// Terminal PR observations for human-driven rows clear a stale Merging lane
/// and notify the board even though they do not complete the row.
#[tokio::test]
async fn mark_merged_clears_human_driven_merging_lane_and_publishes() {
    let logs = log_capture::install();
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "HumanMergedLane", Some("git@github.com:foo/bar.git"));
    let task = chore_in_review_for_product(&db, &product.id, "T", "https://github.com/foo/bar/pull/5");
    db.update_work_item(
        &task,
        WorkItemPatch {
            human_driven: Some(true),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.set_task_merge_queue_state(&task, Some("queued"), Some("{}"))
        .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/foo/bar/pull/5".to_owned(),
    };
    let publisher = RecordingPublisher::default();
    let probe = probe_with_queue_fields(false, None, None, None, false, None);

    assert!(!mark_merged(&db, &publisher, None, &candidate, &probe).await);
    assert!(merge_queue_columns(&db, &task).0.is_none());
    assert!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .any(|(_, item_id, reason)| item_id == &task && reason == "pr_merge_observed")
    );
    let text = String::from_utf8(logs.lock().clone()).unwrap();
    assert!(
        text.contains("merge poller: card Merging lane state changed"),
        "clearing the Merging lane must leave a forensic trace: {text}"
    );
    assert!(
        text.contains("prior_merge_queue_state") && text.contains("queued"),
        "the forensic line must name the lane state that was cleared: {text}"
    );
}

#[test]
fn is_trunk_queue_product_true_for_trunk_queue_mechanism() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkMechanism", Some("git@github.com:foo/bar.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();

    assert!(is_trunk_queue_product(&db, &product.id));
}

#[test]
fn is_trunk_queue_product_false_for_direct_mechanism() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "DirectMechanism", Some("git@github.com:foo/bar.git"));

    assert!(!is_trunk_queue_product(&db, &product.id));
}

#[test]
fn is_trunk_queue_product_false_for_unknown_product() {
    let (_dir, db) = open_db();

    assert!(!is_trunk_queue_product(&db, "does-not-exist"));
}

use boss_protocol::{ProposalKind, ProposalState, QueueCiEvidence, QueueCiRun, RunDoneOutcome, RunDoneProposalPayload};

#[tokio::test]
async fn verified_same_head_requeue_allows_a_later_queue_failure() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/3156";
    let (product_id, chore) = make_chore_in_review(&db, "verified-requeue", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = crate::work::PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.into(),
    };
    let head = "a".repeat(40);
    let queue = "b".repeat(40);
    let base = "c".repeat(40);
    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            &head,
            &queue,
            Some(&base),
            &[],
        )
        .await
    );
    let attempt = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    // The attempt was detected well before the proposal is applied (now), so
    // a failure of the requeued construction can land between the two.
    const ATTEMPT_CREATED: i64 = 1_700_000_000; // 2023-11-14T22:13:20Z
    rusqlite::Connection::open(db.path())
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![attempt.id, ATTEMPT_CREATED.to_string()],
        )
        .unwrap();
    let revision = attempt.revision_task_id.as_ref().unwrap();
    let execution = crate::test_support::create_ready_chore_execution(&db, revision.clone());
    let payload = RunDoneProposalPayload {
        outcome: RunDoneOutcome::Delivered,
        summary: "Verified main rebase and re-enqueued unchanged head".into(),
        question: None,
        superseded_by: None,
        queue_ci_evidence: Some(
            QueueCiEvidence::builder()
                .main_sha(base.clone())
                .verified_head_sha(head.clone())
                .queue_sha(queue.clone())
                .queue_base_sha(base.clone())
                .queue_entry_id("receipt")
                .queue_entry_enqueued_at("2023-12-01T00:00:00Z")
                .runs(vec![QueueCiRun {
                    check_name: "bazel-build-test".into(),
                    source_url: "https://buildkite.com/foo/bar/builds/42".into(),
                    command: "bazel test //...".into(),
                    exit_code: 0,
                    output: "All tests passed".into(),
                    coverage: "Full job".into(),
                }])
                .build(),
        ),
    };
    let result = db
        .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: revision,
            kind: ProposalKind::RunDone,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "requeued",
        })
        .unwrap()
        .unwrap();
    assert_eq!(result.proposal.state, ProposalState::Applied);
    assert!(db.has_verified_queue_delivery(&execution.id, &head).unwrap());
    assert!(db.active_ci_remediation_for_work_item(&chore).unwrap().is_none());
    assert!(db.active_blocked_signals(&chore).unwrap().is_empty());
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
    db.update_work_item(
        revision,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let probe = StubProbe::new();
    probe.states.lock().unwrap().insert(
        pr.into(),
        Ok(PrLifecycleProbe::builder()
            .url(pr)
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .head_ref_oid(head.clone())
            .base_ref_oid(base)
            .head_ref_name("feature")
            .base_ref_name("main")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build()),
    );
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert!(db.active_ci_remediation_for_work_item(&chore).unwrap().is_none());
    assert!(
        db.ci_remediation_exists_for_merge_queue_episode(&chore, &head, &queue)
            .unwrap()
    );
    let next_queue = "d".repeat(40);
    assert!(
        !db.ci_remediation_exists_for_merge_queue_episode(&chore, &head, &next_queue)
            .unwrap()
    );
    // Replay the whole timeline: two coalesced pre-requeue failures at this
    // head (one archived, one never given a row) mint nothing; only the
    // post-requeue failure mints exactly one attempt.
    let event = |queue: &String, created_at: &str| MergeQueueDequeueEvent {
        queue_base_oid: None,
        reason: "failed_checks".to_owned(),
        created_at: Some(created_at.to_owned()),
        pr_head_oid: Some(head.clone()),
        before_commit_oid: Some(queue.clone()),
    };
    let older_queue = "e".repeat(40);
    let mut timeline = vec![
        event(&older_queue, "2020-01-01T00:00:00Z"),
        event(&queue, "2020-01-02T00:00:00Z"),
        // Coalesced into the active attempt after it was created, but before
        // the requeue: the verified requeue supersedes it too.
        event(&"f".repeat(40), "2023-11-20T00:00:00Z"),
    ];
    let mut outcome = SweepOutcome::default();
    let replay = |timeline: &Vec<MergeQueueDequeueEvent>| HashMap::from([(pr.to_owned(), timeline.clone())]);
    check_merge_queue_rebounce(
        &db,
        crate::queue_ci_contract::test_context(publisher.as_ref()),
        &candidate,
        &replay(&timeline),
        &mut outcome,
    )
    .await;
    assert!(db.active_ci_remediation_for_work_item(&chore).unwrap().is_none());
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 1);
    // After the attempt was detected but long before the proposal applied.
    timeline.push(event(&next_queue, "2024-01-01T00:00:00Z"));
    check_merge_queue_rebounce(
        &db,
        crate::queue_ci_contract::test_context(publisher.as_ref()),
        &candidate,
        &replay(&timeline),
        &mut outcome,
    )
    .await;
    check_merge_queue_rebounce(
        &db,
        crate::queue_ci_contract::test_context(publisher.as_ref()),
        &candidate,
        &replay(&timeline),
        &mut outcome,
    )
    .await;
    let next = db.active_ci_remediation_for_work_item(&chore).unwrap().unwrap();
    assert_ne!(next.id, attempt.id);
    assert_eq!(next.before_commit_sha.as_deref(), Some(next_queue.as_str()));
    assert_eq!(db.get_ci_attempts_used(&chore).unwrap(), 2);
}

#[tokio::test]
async fn update_pr_poll_state_populates_github_queue_url_while_waiting_for_checks_with_both_probe_flags_false() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "WaitLink", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/42";
    let t = chore_in_review_for_product(&db, &product.id, "Waiting PR", pr_url);

    db.record_waiting_merge_intent(&t, pr_url, "sha-waiting").unwrap();

    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.url = pr_url.to_owned();
    probe.base_ref_name = Some("main".to_owned());
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert!(
        state.is_none(),
        "locally-waiting intent must keep merge_queue_state=None so the card stays out of the Merging lane"
    );
    assert_eq!(detail["source"], serde_json::json!("github"));
    assert_eq!(
        detail["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/main")
    );
}

#[tokio::test]
async fn update_pr_poll_state_backfills_github_queue_url_on_optimistic_preserved_request() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "OptBackfill", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/43";
    let t = chore_in_review_for_product(&db, &product.id, "Optimistic PR", pr_url);

    // Record an optimistic GitHub request whose blob lacked queue_url (e.g. written before base branch was known).
    let legacy_detail = boss_engine_storage_values::merge_queue_section::queued_no_position_detail();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(&t)
            .pr_url(pr_url)
            .head_sha("sha-opt")
            .build(),
        &legacy_detail,
    )
    .unwrap();

    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.url = pr_url.to_owned();
    probe.head_ref_oid = Some("sha-opt".to_owned());
    probe.base_ref_name = Some("release/v2".to_owned());
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert_eq!(state.as_deref(), Some("queued"));
    assert_eq!(detail["source"], serde_json::json!("github"));
    assert_eq!(
        detail["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/release/v2")
    );
}

#[tokio::test]
async fn renumber_merge_queue_preserves_source_and_queue_url() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "RenumberUrl", Some("git@github.com:foo/bar.git"));
    let t1 = chore_in_review_for_product(&db, &product.id, "First", "https://github.com/foo/bar/pull/1");
    let t2 = chore_in_review_for_product(&db, &product.id, "Second", "https://github.com/foo/bar/pull/2");

    let d1 = serde_json::json!({
        "source": "github",
        "position": 5,
        "state": "QUEUED",
        "enqueued_at": "2026-12-05T10:00:00Z",
        "section_order": 5,
        "queue_url": "https://github.com/foo/bar/queue/main",
    })
    .to_string();
    let d2 = serde_json::json!({
        "source": "github",
        "position": 9,
        "state": "QUEUED",
        "enqueued_at": "2026-12-05T10:05:00Z",
        "section_order": 9,
        "queue_url": "https://github.com/foo/bar/queue/main",
    })
    .to_string();
    db.set_task_merge_queue_state(&t1, Some("queued"), Some(&d1)).unwrap();
    db.set_task_merge_queue_state(&t2, Some("queued"), Some(&d2)).unwrap();

    let publisher = RecordingPublisher::default();
    renumber_merge_queue(&db, &publisher, &product.id).await;

    let (_, after1) = merge_queue_columns(&db, &t1);
    let (_, after2) = merge_queue_columns(&db, &t2);
    assert_eq!(after1["position"], serde_json::json!(1));
    assert_eq!(after1["source"], serde_json::json!("github"));
    assert_eq!(
        after1["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/main")
    );
    assert_eq!(after2["position"], serde_json::json!(2));
    assert_eq!(after2["source"], serde_json::json!("github"));
    assert_eq!(
        after2["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/main")
    );
}

#[tokio::test]
async fn attach_trunk_queue_url_updates_trunk_blob_and_skips_github_or_identical() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "AttachTrunk", Some("git@github.com:brianduff/flunge.git"));
    let pr_url = "https://github.com/brianduff/flunge/pull/101";
    let trunk_task = chore_in_review_for_product(&db, &product.id, "Trunk PR", pr_url);
    let github_task = chore_in_review_for_product(
        &db,
        &product.id,
        "GitHub PR",
        "https://github.com/brianduff/flunge/pull/102",
    );

    let queue_url = "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e";
    db.set_task_merge_queue_state(
        &trunk_task,
        Some("queued"),
        Some(r#"{"source":"trunk","state":"pending"}"#),
    )
    .unwrap();
    db.set_task_merge_queue_state(
        &github_task,
        Some("queued"),
        Some(r#"{"source":"github","position":1,"queue_url":"https://github.com/brianduff/flunge/queue/main"}"#),
    )
    .unwrap();

    let publisher = RecordingPublisher::default();
    crate::merge_queue::attach_trunk_queue_url(
        &db,
        &publisher,
        &product.id,
        &trunk_task,
        pr_url,
        queue_url,
        (Some("brianduff/flunge"), Some("main")),
    )
    .await;
    let (_, detail) = merge_queue_columns(&db, &trunk_task);
    assert_eq!(detail["source"], serde_json::json!("trunk"));
    assert_eq!(detail["queue_url"], serde_json::json!(queue_url));
    assert_eq!(detail["repo"], serde_json::json!("brianduff/flunge"));
    assert_eq!(detail["target_branch"], serde_json::json!("main"));
    assert_eq!(publisher.events.lock().await.len(), 1);

    // Identical URL is a no-op (no extra publish).
    crate::merge_queue::attach_trunk_queue_url(
        &db,
        &publisher,
        &product.id,
        &trunk_task,
        pr_url,
        queue_url,
        (Some("brianduff/flunge"), Some("main")),
    )
    .await;
    assert_eq!(publisher.events.lock().await.len(), 1);

    // A non-specific URL never downgrades a specific `/merge-queue/<uuid>` URL.
    crate::merge_queue::attach_trunk_queue_url(
        &db,
        &publisher,
        &product.id,
        &trunk_task,
        pr_url,
        "https://app.trunk.io",
        (Some("brianduff/flunge"), Some("main")),
    )
    .await;
    let (_, after_fallback) = merge_queue_columns(&db, &trunk_task);
    assert_eq!(after_fallback["queue_url"], serde_json::json!(queue_url));
    assert_eq!(publisher.events.lock().await.len(), 1);

    // GitHub blob is untouched.
    crate::merge_queue::attach_trunk_queue_url(
        &db,
        &publisher,
        &product.id,
        &github_task,
        "https://github.com/brianduff/flunge/pull/102",
        queue_url,
        (Some("brianduff/flunge"), Some("main")),
    )
    .await;
    let (_, gh_detail) = merge_queue_columns(&db, &github_task);
    assert_eq!(gh_detail["source"], serde_json::json!("github"));
    assert_eq!(
        gh_detail["queue_url"],
        serde_json::json!("https://github.com/brianduff/flunge/queue/main")
    );
    assert_eq!(publisher.events.lock().await.len(), 1);
}

#[tokio::test]
async fn update_pr_poll_state_trunk_without_check_run_populates_queue_url_and_upgrades_when_check_run_arrives() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkNoCheck", Some("git@github.com:brianduff/flunge.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let pr_url = "https://github.com/brianduff/flunge/pull/200";
    let t = chore_in_review_for_product(&db, &product.id, "Trunk PR", pr_url);

    // Simulate a pre-deploy Trunk queued blob without queue_url and a PR probe with no Trunk check run yet.
    db.set_task_merge_queue_state(&t, Some("queued"), Some(r#"{"source":"trunk","state":"pending"}"#))
        .unwrap();
    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.url = pr_url.to_owned();
    probe.base_ref_name = Some("main".to_owned());
    probe.trunk_queue_details_url = None;

    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (_, detail_before_check) = merge_queue_columns(&db, &t);
    assert_eq!(detail_before_check["source"], serde_json::json!("trunk"));
    assert!(
        detail_before_check.get("queue_url").is_none() || detail_before_check["queue_url"].is_null(),
        "cold start must not publish https://app.trunk.io as a queue URL; got {detail_before_check}"
    );

    // Once the Trunk check run appears, it caches the specific URL and upgrades the task.
    probe.trunk_queue_details_url =
        Some("https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e/200".to_owned());
    probe.trunk_queue_check_branch = Some("main".to_owned());
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (_, detail_after_check) = merge_queue_columns(&db, &t);
    assert_eq!(
        detail_after_check["queue_url"],
        serde_json::json!("https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e")
    );
    assert_eq!(
        db.get_trunk_queue_url("brianduff/flunge", "main").unwrap().as_deref(),
        Some("https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e")
    );
}

#[test]
fn resolve_trunk_queue_url_is_scoped_to_repo_and_branch_and_never_uses_homepage() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkResolve", Some("git@github.com:brianduff/flunge.git"));
    let pr_url = "https://github.com/brianduff/flunge/pull/300";
    let t = chore_in_review_for_product(&db, &product.id, "Trunk PR", pr_url);
    let main_url = "https://app.trunk.io/flunge/merge-queue/main-uuid";
    let other_url = "https://app.trunk.io/other/merge-queue/other-uuid";
    db.record_trunk_queue_url("brianduff/flunge", "main", main_url).unwrap();
    db.record_trunk_queue_url("other/repo", "main", other_url).unwrap();

    assert_eq!(
        crate::trunk_merge::resolve_trunk_queue_url(&db, &t, Some("brianduff/flunge"), Some("main")).as_deref(),
        Some(main_url)
    );
    assert!(
        crate::trunk_merge::resolve_trunk_queue_url(&db, &t, Some("brianduff/flunge"), Some("release/v2")).is_none(),
        "a branch miss must not borrow main's queue URL"
    );
    assert_eq!(
        crate::trunk_merge::resolve_trunk_queue_url(&db, &t, Some("other/repo"), Some("main")).as_deref(),
        Some(other_url)
    );
    db.set_task_merge_queue_state(
        &t,
        None,
        Some(r#"{"source":"trunk","queue_url":"https://app.trunk.io/flunge/merge-queue/stale-uuid","repo":"brianduff/flunge","target_branch":"main"}"#),
    )
    .unwrap();
    assert!(
        crate::trunk_merge::resolve_trunk_queue_url(&db, &t, Some("brianduff/flunge"), Some("release/v2")).is_none(),
        "retargeting must not reuse a stored URL for a different branch"
    );
    assert!(crate::trunk_merge::resolve_trunk_queue_url(&db, &t, None, None).is_some());
    assert!(!crate::trunk_merge::is_specific_trunk_queue_url("https://app.trunk.io"));
}

#[tokio::test]
async fn update_pr_poll_state_github_waiting_urls_are_derived_per_pr_base() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TwoBases", Some("git@github.com:foo/bar.git"));
    let main_pr = "https://github.com/foo/bar/pull/1";
    let release_pr = "https://github.com/foo/bar/pull/2";
    let other_pr = "https://github.com/other/repo/pull/3";
    let t_main = chore_in_review_for_product(&db, &product.id, "Main PR", main_pr);
    let t_release = chore_in_review_for_product(&db, &product.id, "Release PR", release_pr);
    let t_other = chore_in_review_for_product(&db, &product.id, "Other repo", other_pr);
    db.record_waiting_merge_intent(&t_main, main_pr, "sha-main").unwrap();
    db.record_waiting_merge_intent(&t_release, release_pr, "sha-rel")
        .unwrap();
    db.record_waiting_merge_intent(&t_other, other_pr, "sha-other").unwrap();
    let publisher = RecordingPublisher::default();

    let mut main_probe = probe_with_queue_fields(false, None, None, None, false, None);
    main_probe.url = main_pr.to_owned();
    main_probe.base_ref_name = Some("main".to_owned());
    update_pr_poll_state(
        &db,
        &publisher,
        &PendingMergeCheck {
            work_item_id: t_main.clone(),
            product_id: product.id.clone(),
            pr_url: main_pr.to_owned(),
        },
        &main_probe,
        None,
        "test",
    )
    .await;

    let mut release_probe = probe_with_queue_fields(false, None, None, None, false, None);
    release_probe.url = release_pr.to_owned();
    release_probe.base_ref_name = Some("release/v2".to_owned());
    update_pr_poll_state(
        &db,
        &publisher,
        &PendingMergeCheck {
            work_item_id: t_release.clone(),
            product_id: product.id.clone(),
            pr_url: release_pr.to_owned(),
        },
        &release_probe,
        None,
        "test",
    )
    .await;

    let mut other_probe = probe_with_queue_fields(false, None, None, None, false, None);
    other_probe.url = other_pr.to_owned();
    other_probe.base_ref_name = Some("main".to_owned());
    update_pr_poll_state(
        &db,
        &publisher,
        &PendingMergeCheck {
            work_item_id: t_other.clone(),
            product_id: product.id.clone(),
            pr_url: other_pr.to_owned(),
        },
        &other_probe,
        None,
        "test",
    )
    .await;

    let (_, main_detail) = merge_queue_columns(&db, &t_main);
    let (_, release_detail) = merge_queue_columns(&db, &t_release);
    let (_, other_detail) = merge_queue_columns(&db, &t_other);
    assert_eq!(
        main_detail["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/main")
    );
    assert_eq!(
        release_detail["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/release/v2")
    );
    assert_eq!(
        other_detail["queue_url"],
        serde_json::json!("https://github.com/other/repo/queue/main")
    );
}

#[tokio::test]
async fn update_pr_poll_state_reassert_replaces_pending_github_blob_after_ci_fail_demotion() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "PendingReassert", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/8";
    let t = chore_in_review_for_product(&db, &product.id, "T", pr_url);
    db.record_waiting_merge_intent(&t, pr_url, "head-8").unwrap();
    let queued = boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(Some(
        "https://github.com/foo/bar/queue/main",
    ));
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(&t)
            .pr_url(pr_url)
            .head_sha("head-8")
            .build(),
        &queued,
    )
    .unwrap();

    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();

    let mut failing = probe_with_queue_fields(false, None, None, None, true, Some("2026-07-10T11:54:54Z"));
    failing.url = pr_url.to_owned();
    failing.head_ref_oid = Some("head-8".to_owned());
    failing.base_ref_name = Some("main".to_owned());
    failing.state = PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![failure("ci/test", "FAILURE")]));
    update_pr_poll_state(&db, &publisher, &candidate, &failing, None, "test").await;
    let (demoted_state, demoted_detail) = merge_queue_columns(&db, &t);
    assert!(demoted_state.is_none());
    assert_eq!(
        demoted_detail,
        serde_json::Value::Null,
        "CI-fail demotion must not write a pending GitHub blob"
    );

    let leftover =
        boss_engine_storage_values::merge_queue_section::pending_github_detail("https://github.com/foo/bar/queue/main");
    db.update_task_pending_merge_queue_detail(&t, &leftover).unwrap();

    let mut empty = probe_with_queue_fields(false, None, None, None, false, None);
    empty.url = pr_url.to_owned();
    empty.head_ref_oid = Some("head-8".to_owned());
    empty.base_ref_name = Some("main".to_owned());
    update_pr_poll_state(&db, &publisher, &candidate, &empty, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert_eq!(state.as_deref(), Some("queued"));
    assert_eq!(
        detail["section_order"],
        serde_json::json!(QUEUED_NO_POSITION_SECTION_ORDER)
    );
    assert_eq!(
        detail["queue_url"],
        serde_json::json!("https://github.com/foo/bar/queue/main")
    );
}

#[tokio::test]
async fn update_pr_poll_state_clears_minimal_trunk_pending_after_local_intent_ends() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkPendingClear", Some("git@github.com:brianduff/flunge.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let pr_url = "https://github.com/brianduff/flunge/pull/400";
    let t = chore_in_review_for_product(&db, &product.id, "Trunk wait", pr_url);
    let queue_url = "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e";
    db.record_trunk_queue_url("brianduff/flunge", "main", queue_url)
        .unwrap();
    let intent = db.record_waiting_merge_intent(&t, pr_url, "sha-wait").unwrap();

    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.url = pr_url.to_owned();
    probe.base_ref_name = Some("main".to_owned());
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert!(state.is_none());
    assert_eq!(detail["source"], serde_json::json!("trunk"));
    assert_eq!(detail["queue_url"], serde_json::json!(queue_url));
    assert!(detail.get("state").is_none() || detail["state"].is_null());

    db.end_merge_intent(
        &intent.id,
        &crate::work::MergeIntentEnd {
            status: boss_protocol::MERGE_INTENT_WITHDRAWN,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: None,
            decided_head_sha: None,
        },
    )
    .unwrap();
    publisher.events.lock().await.clear();
    publisher.runtime_events.lock().await.clear();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (after_state, after_detail) = merge_queue_columns(&db, &t);
    assert!(after_state.is_none());
    assert_eq!(
        after_detail,
        serde_json::Value::Null,
        "ending a local wait before Trunk submit must clear the pending blob"
    );
    let runtime = publisher.runtime_events.lock().await.clone();
    assert!(
        runtime.iter().any(|(product_id, work_item_id, reason)| {
            product_id == &product.id && work_item_id == &t && reason == "trunk_queue_url_cleared"
        }),
        "clearing the pending blob must publish a runtime-changed event; got {runtime:?}"
    );
}

#[tokio::test]
async fn update_pr_poll_state_ignores_trunk_check_named_for_a_different_branch() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkWrongBranch", Some("git@github.com:brianduff/flunge.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let pr_url = "https://github.com/brianduff/flunge/pull/500";
    let t = chore_in_review_for_product(&db, &product.id, "Retargeted PR", pr_url);
    db.set_task_merge_queue_state(&t, Some("queued"), Some(r#"{"source":"trunk","state":"pending"}"#))
        .unwrap();

    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.url = pr_url.to_owned();
    probe.base_ref_name = Some("release/v2".to_owned());
    probe.trunk_queue_details_url = Some("https://app.trunk.io/flunge/merge-queue/main-uuid/500".to_owned());
    probe.trunk_queue_check_branch = Some("main".to_owned());

    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    assert!(
        db.get_trunk_queue_url("brianduff/flunge", "release/v2")
            .unwrap()
            .is_none(),
        "a Trunk Merge Queue (main) leaf must not be cached under release/v2"
    );
    assert!(
        db.get_trunk_queue_url("brianduff/flunge", "main").unwrap().is_none(),
        "a mismatched check must not be recorded under the check's own branch from this PR's base"
    );
    let (_, detail) = merge_queue_columns(&db, &t);
    assert!(
        detail.get("queue_url").is_none() || detail["queue_url"].is_null(),
        "mismatched check must not attach main's URL to the release/v2 card; got {detail}"
    );

    probe.trunk_queue_check_branch = Some("release/v2".to_owned());
    probe.trunk_queue_details_url = Some("https://app.trunk.io/flunge/merge-queue/release-uuid/500".to_owned());
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
    assert_eq!(
        db.get_trunk_queue_url("brianduff/flunge", "release/v2")
            .unwrap()
            .as_deref(),
        Some("https://app.trunk.io/flunge/merge-queue/release-uuid")
    );
    assert!(db.get_trunk_queue_url("brianduff/flunge", "main").unwrap().is_none());
}

#[tokio::test]
async fn update_pr_poll_state_drops_stale_trunk_queue_url_on_retarget_cache_miss() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "TrunkRetarget", Some("git@github.com:brianduff/flunge.git"));
    db.set_product_merge_mechanism(&product.id, Some("trunk_queue"))
        .unwrap();
    let pr_url = "https://github.com/brianduff/flunge/pull/600";
    let t = chore_in_review_for_product(&db, &product.id, "Retarget wait", pr_url);
    let main_url = "https://app.trunk.io/flunge/merge-queue/main-uuid";
    db.record_trunk_queue_url("brianduff/flunge", "main", main_url).unwrap();
    db.record_waiting_merge_intent(&t, pr_url, "sha-retarget").unwrap();
    db.update_task_pending_merge_queue_detail(
        &t,
        r#"{"source":"trunk","queue_url":"https://app.trunk.io/flunge/merge-queue/main-uuid","repo":"brianduff/flunge","target_branch":"main"}"#,
    )
    .unwrap();

    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.url = pr_url.to_owned();
    probe.base_ref_name = Some("release/v2".to_owned());
    let candidate = PendingMergeCheck {
        work_item_id: t.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;

    let (state, detail) = merge_queue_columns(&db, &t);
    assert!(state.is_none());
    assert_eq!(detail["source"], serde_json::json!("trunk"));
    assert!(
        detail.get("queue_url").is_none() || detail["queue_url"].is_null(),
        "retarget to an uncached branch must drop main's stored queue_url; got {detail}"
    );
    assert_eq!(detail["target_branch"], serde_json::json!("release/v2"));
    assert!(
        db.get_trunk_queue_url("brianduff/flunge", "release/v2")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        db.get_trunk_queue_url("brianduff/flunge", "main").unwrap().as_deref(),
        Some(main_url)
    );
}

#[test]
fn force_push_after_dequeue_attributes_pre_rebase_head_even_when_commit_pruned_or_authored_early() {
    assert!(
        crate::merge_queue::DEQUEUE_EVENTS_FIELDS.contains("beforeCommit { oid } afterCommit { oid }"),
        "GraphQL selection must request HeadRefForcePushedEvent.beforeCommit so pruned pre-rebase heads survive"
    );

    // Exact mono#4181 shape: the pre-rebase PullRequestCommit was pruned from
    // `timelineItems` when the CI-fix worker rebased and force-pushed.
    let pruned_nodes = serde_json::json!([
        {
            "__typename": "RemovedFromMergeQueueEvent",
            "reason": "FAILED_CHECKS",
            "createdAt": "2026-12-03T17:51:59Z",
            "beforeCommit": { "oid": "0dd2e750", "parents": { "nodes": [{ "oid": "base000" }] } }
        },
        {
            "__typename": "PullRequestCommit",
            "commit": { "oid": "5b4ab554" }
        },
        {
            "__typename": "HeadRefForcePushedEvent",
            "beforeCommit": { "oid": "8c57a251" },
            "afterCommit": { "oid": "5b4ab554" }
        }
    ]);
    let parsed = parse_dequeue_event_nodes(pruned_nodes.as_array().unwrap());
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].pr_head_oid.as_deref(), Some("8c57a251"));

    // Locally-authored rebase commit whose `committedDate` precedes the dequeue
    // while `HeadRefForcePushedEvent.createdAt` follows it.
    let early_commit_nodes = serde_json::json!([
        {
            "__typename": "PullRequestCommit",
            "commit": { "oid": "5b4ab554" }
        },
        {
            "__typename": "RemovedFromMergeQueueEvent",
            "reason": "FAILED_CHECKS",
            "createdAt": "2026-12-03T17:51:59Z",
            "beforeCommit": { "oid": "0dd2e750", "parents": { "nodes": [{ "oid": "base000" }] } }
        },
        {
            "__typename": "HeadRefForcePushedEvent",
            "beforeCommit": { "oid": "8c57a251" },
            "afterCommit": { "oid": "5b4ab554" }
        }
    ]);
    let parsed_early = parse_dequeue_event_nodes(early_commit_nodes.as_array().unwrap());
    assert_eq!(parsed_early.len(), 1);
    assert_eq!(parsed_early[0].pr_head_oid.as_deref(), Some("8c57a251"));
}

#[tokio::test]
async fn replayed_force_push_timeline_reconciles_null_dequeue_head_and_clears_stale_card_failure() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/spinyfin/mono/pull/4181";
    let (product_id, chore) = make_chore_in_review(&db, "C-4181-replay", pr);
    let publisher = Arc::new(RecordingPublisher::default());
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id: product_id.clone(),
        pr_url: pr.to_owned(),
    };

    // Seed the exact mono#4181 stranded state: an un-attributed failed_checks
    // departure (`github_dequeue_head_sha = NULL`, no active merge_intents row),
    // a retired `mq:8c57a251` attempt (`merge_queue_trigger_superseded`), and a
    // newer green+conflicting head `5b4ab554`.
    let dequeue_ts = chrono::DateTime::parse_from_rfc3339("2026-12-03T17:51:59Z")
        .unwrap()
        .timestamp();
    db.note_merge_intent_left_queue_at_head(&chore, pr, "FAILED_CHECKS", dequeue_ts, None)
        .unwrap();
    assert!(
        ci_watch::on_merge_queue_rebounce_detected(
            &db,
            crate::queue_ci_contract::test_context(publisher.as_ref()),
            &candidate,
            "8c57a251",
            "0dd2e750",
            Some("base000"),
            &[failure("bazel-build-test", "FAILURE")],
        )
        .await
    );
    let probe = StubProbe::new();
    probe.states.lock().unwrap().insert(
        pr.into(),
        Ok(PrLifecycleProbe::builder()
            .url(pr)
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Conflict,
                ci: OpenPrCiStatus::Clean,
            }))
            .head_ref_oid("5b4ab554")
            .base_ref_oid("base111")
            .head_ref_name("feat")
            .base_ref_name("main")
            .raw_mergeable("CONFLICTING")
            .raw_merge_state_status("DIRTY")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .pr_checks(vec![
                boss_observation_contracts::PrHeadCheck {
                    name: "buildkite/mono/bazel-build-test".into(),
                    state: "passed".into(),
                    status_label: "passed".into(),
                    conclusion: None,
                    target_url: Some("https://buildkite.com/spinyfin/mono/builds/101".into()),
                    is_required: true,
                },
                boss_observation_contracts::PrHeadCheck {
                    name: "buildkite/mono/checks".into(),
                    state: "passed".into(),
                    status_label: "passed".into(),
                    conclusion: None,
                    target_url: Some("https://buildkite.com/spinyfin/mono/builds/102".into()),
                    is_required: true,
                },
            ])
            .build()),
    );

    let timeline_nodes = serde_json::json!([
        {
            "__typename": "RemovedFromMergeQueueEvent",
            "reason": "FAILED_CHECKS",
            "createdAt": "2026-12-03T17:51:59Z",
            "beforeCommit": { "oid": "0dd2e750", "parents": { "nodes": [{ "oid": "base000" }] } }
        },
        {
            "__typename": "PullRequestCommit",
            "commit": { "oid": "5b4ab554" }
        },
        {
            "__typename": "HeadRefForcePushedEvent",
            "beforeCommit": { "oid": "8c57a251" },
            "afterCommit": { "oid": "5b4ab554" }
        }
    ]);
    let events = HashMap::from([(
        pr.to_owned(),
        parse_dequeue_event_nodes(timeline_nodes.as_array().unwrap()),
    )]);

    crate::merge_queue::TEST_DEQUEUE_EVENTS
        .scope(events, async {
            run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
        })
        .await;

    let card = db
        .get_work_tree(&product_id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore)
        .unwrap();
    assert_eq!(card.ci_required_state.as_deref(), Some("success"));
    let detail_json: serde_json::Value = serde_json::from_str(
        card.ci_required_detail
            .as_deref()
            .expect("current head checks persisted"),
    )
    .unwrap();
    assert_eq!(detail_json.as_array().unwrap().len(), 2);
    assert_eq!(detail_json[0]["name"], "buildkite/mono/bazel-build-test");
    assert_eq!(detail_json[0]["state"], "passed");
    assert_eq!(
        detail_json[0]["target_url"],
        "https://buildkite.com/spinyfin/mono/builds/101"
    );
    assert_eq!(
        card.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_CONFLICT),
        "once force-push beforeCommit reconciles the old dequeue head, current head shows conflict rather than queue_rejected_ci"
    );

    let rem_entries = db.open_remediation_state().unwrap();
    let ci_entry = rem_entries
        .iter()
        .find(|e| e.kind == "ci" && e.work_item_id.as_deref() == Some(chore.as_str()))
        .expect("superseded attempt row should still be in open_remediation_state");
    assert_eq!(ci_entry.status, "abandoned");
    assert_eq!(
        ci_entry.failure_reason.as_deref(),
        Some("merge_queue_trigger_superseded")
    );
    assert_eq!(
        ci_entry.extra.get("repair_stopped").map(String::as_str),
        Some("false"),
        "superseded old-head remediation must never project repair_stopped=true"
    );
}

struct GatedProbe {
    result: PrLifecycleProbe,
    started: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait]
impl MergeProbe for GatedProbe {
    async fn probe(&self, _pr_url: &str) -> Result<PrLifecycleProbe> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(self.result.clone())
    }
}

#[tokio::test]
async fn on_demand_refresh_keeps_newer_green_when_older_failed_probe_finishes_later() {
    let (_dir, db) = open_db_arc();
    let pr = "https://github.com/example/race-recheck/pull/1";
    let (product_id, chore) = make_chore_in_review(&db, "race-recheck", pr);
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    let mut failed = probe_ci_failing(pr, "old_failed");
    failed.pr_checks = vec![boss_observation_contracts::PrHeadCheck {
        name: "ci/test".into(),
        state: "failed".into(),
        status_label: "failed".into(),
        conclusion: Some("FAILURE".into()),
        target_url: None,
        is_required: true,
    }];
    let mut green = probe_ci_clean(pr, "new_green");
    green.pr_checks = vec![boss_observation_contracts::PrHeadCheck {
        name: "ci/test".into(),
        state: "passed".into(),
        status_label: "passed".into(),
        conclusion: None,
        target_url: None,
        is_required: true,
    }];

    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let old_probe = GatedProbe {
        result: failed,
        started: started.clone(),
        release: release.clone(),
    };
    let new_probe = StubProbe::new();
    new_probe.set_probe(pr, green);

    let db_old = db.clone();
    let candidate_old = candidate.clone();
    let publisher_old = RecordingPublisher::default();
    let old_join = tokio::spawn(async move {
        crate::merge_queue::TEST_DEQUEUE_EVENTS
            .scope(std::collections::HashMap::new(), async {
                crate::reconcile_pr_on_demand(&db_old, &old_probe, &publisher_old, &candidate_old).await
            })
            .await
    });
    started.notified().await;

    let db_new = db.clone();
    let publisher_new = RecordingPublisher::default();
    let new_join = tokio::spawn(async move {
        crate::merge_queue::TEST_DEQUEUE_EVENTS
            .scope(std::collections::HashMap::new(), async {
                crate::reconcile_pr_on_demand(&db_new, new_probe.as_ref(), &publisher_new, &candidate).await
            })
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    release.notify_one();
    old_join.await.unwrap().unwrap();
    new_join.await.unwrap().unwrap();

    let WorkItem::Chore(card) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(card.ci_required_state.as_deref(), Some("success"));
    let snapshot = db.get_pr_status_snapshot(&chore).unwrap().unwrap();
    assert_eq!(snapshot.head_sha.as_deref(), Some("new_green"));
    let detail: serde_json::Value = serde_json::from_str(card.ci_required_detail.as_deref().unwrap()).unwrap();
    assert_eq!(detail[0]["name"], "ci/test");
    assert_eq!(detail[0]["state"], "passed");
}

#[test]
fn open_remediation_state_batches_repair_stopped_for_every_ci_row() {
    let dir = tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
    let mut ids = Vec::new();
    for n in [1i64, 2] {
        let pr = format!("https://github.com/foo/bar/pull/{n}");
        let (product_id, chore) = make_chore_in_review(&db, &format!("repair-stopped-{n}"), &pr);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?1 WHERE id = ?2",
                rusqlite::params![format!("head-{n}"), chore],
            )
            .unwrap();
        let attempt = db
            .insert_ci_remediation(crate::work::CiRemediationInsertInput {
                product_id,
                work_item_id: chore,
                pr_url: pr,
                pr_number: n,
                head_branch: "feature".into(),
                head_sha_at_trigger: format!("head-{n}"),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "pr_branch_ci".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_failed(&attempt.id, "worker_failed").unwrap();
        ids.push(attempt.id);
    }
    let snapshot = db.open_remediation_state().unwrap();
    let ci_rows: Vec<_> = snapshot.iter().filter(|row| row.kind == "ci").collect();
    assert_eq!(ci_rows.len(), 2);
    for row in ci_rows {
        assert_eq!(
            row.extra.get("repair_stopped").map(String::as_str),
            Some("true"),
            "failed attempt on the current head projects repair_stopped"
        );
        assert!(ids.contains(&row.id));
    }
}

#[test]
fn display_checks_preserve_review_and_trunk_without_marking_them_required() {
    let leaves = vec![
        serde_json::json!({"name": "Trunk Merge Queue (main)", "conclusion": "FAILURE", "status": "COMPLETED", "isRequired": true}),
        serde_json::json!({"context": "Owner Approval", "state": "PENDING"}),
        serde_json::json!({"name": "build", "conclusion": "FAILURE", "status": "COMPLETED", "isRequired": true}),
    ];
    let checks = crate::classify::head_checks_from_leaves(
        &leaves,
        crate::classify::review_signal_checks_for_owner("linkedin-eng"),
    );
    assert_eq!(checks.len(), 3);
    assert_eq!(
        checks
            .iter()
            .filter(|check| check.is_required)
            .map(|check| check.name.as_str())
            .collect::<Vec<_>>(),
        vec!["build"]
    );
    let unconfigured = crate::classify::head_checks_from_leaves(&leaves, &[]);
    assert!(
        unconfigured
            .iter()
            .find(|check| check.name == "Owner Approval")
            .unwrap()
            .is_required
    );
}
#[tokio::test]
async fn full_sweep_cannot_overwrite_newer_click_with_older_failed_snapshot() {
    let (_dir, db) = open_db_arc();
    let pr = "https://github.com/example/full-sweep-race/pull/1";
    let (product_id, chore) = make_chore_in_review(&db, "full-sweep-race", pr);
    let candidate = PendingMergeCheck {
        work_item_id: chore.clone(),
        product_id,
        pr_url: pr.to_owned(),
    };

    let mut failed = probe_ci_failing(pr, "old_failed");
    failed.pr_checks = vec![boss_observation_contracts::PrHeadCheck {
        name: "ci/test".into(),
        state: "failed".into(),
        status_label: "failed".into(),
        conclusion: Some("FAILURE".into()),
        target_url: None,
        is_required: true,
    }];
    let mut green = probe_ci_clean(pr, "new_green");
    green.pr_checks = vec![boss_observation_contracts::PrHeadCheck {
        name: "ci/test".into(),
        state: "passed".into(),
        status_label: "passed".into(),
        conclusion: None,
        target_url: None,
        is_required: true,
    }];

    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let old_probe = GatedProbe {
        result: failed,
        started: started.clone(),
        release: release.clone(),
    };
    let new_probe = StubProbe::new();
    new_probe.set_probe(pr, green);

    let db_old = db.clone();
    let candidate_old = candidate.clone();
    let publisher_old = RecordingPublisher::default();
    let old_join = tokio::spawn(async move {
        crate::merge_queue::TEST_DEQUEUE_EVENTS
            .scope(std::collections::HashMap::new(), async {
                let urls = vec![candidate_old.pr_url.clone()];
                let sequences = crate::pass::allocate_source_observation_sequences(&db_old, &urls);
                let results = old_probe.probe_batch(&urls).await;
                crate::sweep::sweep_one(
                    &db_old,
                    &results,
                    &sequences,
                    (&publisher_old, "full_sweep"),
                    crate::sweep::SweepHandlers {
                        cube_client: None,
                        completion_handler: None,
                        host: None,
                        parked_ids: None,
                    },
                    &candidate_old,
                    &mut crate::SweepOutcome::default(),
                )
                .await;
            })
            .await
    });
    started.notified().await;

    let db_new = db.clone();
    let publisher_new = RecordingPublisher::default();
    let new_join = tokio::spawn(async move {
        crate::merge_queue::TEST_DEQUEUE_EVENTS
            .scope(std::collections::HashMap::new(), async {
                crate::reconcile_pr_on_demand(&db_new, new_probe.as_ref(), &publisher_new, &candidate).await
            })
            .await
    });
    new_join.await.unwrap().unwrap();
    release.notify_one();
    old_join.await.unwrap();

    let WorkItem::Chore(card) = db.get_work_item(&chore).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(card.ci_required_state.as_deref(), Some("success"));
    let snapshot = db.get_pr_status_snapshot(&chore).unwrap().unwrap();
    assert_eq!(snapshot.head_sha.as_deref(), Some("new_green"));
    let detail: serde_json::Value = serde_json::from_str(card.ci_required_detail.as_deref().unwrap()).unwrap();
    assert_eq!(detail[0]["name"], "ci/test");
    assert_eq!(detail[0]["state"], "passed");
}
