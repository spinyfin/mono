use super::*;
use crate::merge_queue::{TEST_DEQUEUE_EVENTS, TEST_DEQUEUE_RUNNER, TEST_QUEUE_FAILURES};
use std::os::unix::process::ExitStatusExt;
use std::sync::Mutex as StdMutex;

fn card(db: &WorkDb, task: &str) -> boss_protocol::Task {
    match db.get_work_item(task).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a task, got {other:?}"),
    }
}

const PR_BASE: &str = "https://github.com/foo/bar/pull";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueExit {
    /// The PR left the queue because it merged; the lifecycle poll settles it.
    Merged,
    /// A genuine departure. The bool is whether work-db ends the standing
    /// merge request; `merge_conflict` stays standing for the conflict lane.
    Removed { request_ends: bool },
}

fn removal_exit(reason: &str) -> (String, QueueExit) {
    (
        reason.to_owned(),
        QueueExit::Removed {
            request_ends: !boss_work_db::merge_queue_reason_keeps_request(reason),
        },
    )
}

/// One source of truth for dequeue-reason coverage. The success spellings
/// derive from the production list so these cases cannot drift from the
/// guard. The engine-fixable removals come from work-db's own list, and the
/// representative unknown/removal reasons take their expectation from the
/// same classifier, so no reason-to-outcome table is hand-copied here.
fn queue_exit_cases() -> Vec<(String, QueueExit)> {
    MERGE_QUEUE_SUCCESS_REASONS
        .iter()
        .flat_map(|reason| [reason.to_ascii_lowercase(), reason.to_ascii_uppercase()])
        .map(|reason| (reason, QueueExit::Merged))
        .chain(
            boss_work_db::MERGE_QUEUE_ENGINE_FIXABLE_REASONS
                .iter()
                .map(|reason| removal_exit(reason))
                .chain(
                    ["manual_removal", "queue_cleared", "new_github_reason"]
                        .into_iter()
                        .map(removal_exit),
                ),
        )
        .collect()
}

#[tokio::test]
async fn successful_queue_exit_waits_for_lifecycle_without_removal_alarm() {
    for (reason, exit) in queue_exit_cases() {
        if exit != QueueExit::Merged {
            continue;
        }
        let (_dir, db) = open_db();
        let pr = format!("{PR_BASE}/94");
        let (product_id, task) = make_chore_in_review(&db, "Queue merge", &pr);
        let candidate = PendingMergeCheck {
            work_item_id: task.clone(),
            product_id,
            pr_url: pr.clone(),
        };
        let publisher = RecordingPublisher::default();
        db.record_github_merge_intent(
            crate::work::GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url(pr.clone())
                .head_sha("head-94")
                .build(),
            "{}",
        )
        .unwrap();
        db.record_merge_intent(&task, &pr, Some("head-94")).unwrap();
        for table in ["github_merge_intents", "merge_intents"] {
            db.connect()
                .unwrap()
                .execute(
                    &format!("UPDATE {table} SET created_at = '100' WHERE work_item_id = ?1"),
                    [&task],
                )
                .unwrap();
        }
        let mut probe = PrLifecycleProbe::builder()
            .url(pr.clone())
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .head_ref_oid("head-94")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build();
        let events = TEST_DEQUEUE_RUNNER
            .scope(
                github(Arc::new(StdMutex::new(Vec::new())), &reason),
                fetch_merge_queue_dequeue_events_batch(std::slice::from_ref(&pr)),
            )
            .await;
        // Queue membership disappears before the lifecycle read reports merged.
        // Replaying that window must never persist a rejection or end intent.
        for _ in 0..2 {
            update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
            clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;
            let current = card(&db, &task);
            assert_eq!(current.merge_queue_state.as_deref(), Some("queued"), "{reason}");
            assert!(current.merge_blocking_state.is_none(), "{reason}");
            assert!(db.active_merge_intent(&task, &pr).unwrap().is_some(), "{reason}");
            assert!(
                db.get_active_github_merge_intent(&task, &pr).unwrap().is_some(),
                "{reason}"
            );
            let stored_reason: Option<String> = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT github_dequeue_reason FROM tasks WHERE id = ?1",
                    [&task],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored_reason, None, "{reason}");
        }
        probe.state = PrLifecycleState::Merged;
        assert!(mark_merged(&db, &publisher, None, &candidate, &probe).await);
        clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;
        let current = card(&db, &task);
        assert!(current.status.is_terminal());
        assert!(current.merge_blocking_state.is_none());
        assert!(db.active_merge_intent(&task, &pr).unwrap().is_none());
        assert!(
            publisher
                .events
                .lock()
                .await
                .iter()
                .all(|(_, _, reason)| reason != "github_merge_intent_dequeued")
        );
    }
}

#[tokio::test]
async fn genuine_queue_removals_end_intent_and_persist_removal_on_first_observation() {
    for (reason, exit) in queue_exit_cases() {
        let QueueExit::Removed { request_ends } = exit else {
            continue;
        };
        let (_dir, db) = open_db();
        let pr = format!("{PR_BASE}/94");
        let (product_id, task) = make_chore_in_review(&db, "Queue departure", &pr);
        let candidate = PendingMergeCheck {
            work_item_id: task.clone(),
            product_id,
            pr_url: pr.clone(),
        };
        let publisher = RecordingPublisher::default();
        db.record_github_merge_intent(
            crate::work::GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url(pr.clone())
                .head_sha("head-94")
                .build(),
            "{}",
        )
        .unwrap();
        let request = db.record_merge_intent(&task, &pr, Some("head-94")).unwrap();
        for table in ["github_merge_intents", "merge_intents"] {
            db.connect()
                .unwrap()
                .execute(
                    &format!("UPDATE {table} SET created_at = '100' WHERE work_item_id = ?1"),
                    [&task],
                )
                .unwrap();
        }
        let probe = PrLifecycleProbe::builder()
            .url(pr.clone())
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .head_ref_oid("head-94")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build();
        update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
        assert_eq!(card(&db, &task).merge_queue_state.as_deref(), Some("queued"));
        let events = TEST_DEQUEUE_RUNNER
            .scope(
                github(Arc::new(StdMutex::new(Vec::new())), &reason),
                fetch_merge_queue_dequeue_events_batch(std::slice::from_ref(&pr)),
            )
            .await;

        // One observation is enough: a genuine removal must not wait for a
        // later lifecycle poll, a timer, or an engine-known reason.
        clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;

        let current = card(&db, &task);
        // A conflict is the engine's to fix under the request that stands, and
        // the card says so in the same write that records the removal. Any
        // other standing request keeps the card in Merging.
        let resolving = !request_ends && reason == "merge_conflict";
        let expected = match (request_ends, resolving) {
            (true, _) => None,
            (false, true) => Some("resolving_conflicts"),
            (false, false) => Some("merge_requested"),
        };
        assert_eq!(current.merge_queue_state.as_deref(), expected, "{reason}");
        let blocking = current.merge_blocking_state.as_ref();
        assert_eq!(
            blocking.is_some_and(|state| state.kind == boss_protocol::MERGE_BLOCKING_KIND_RESOLVING_CONFLICT),
            resolving,
            "{reason}: {blocking:?}"
        );
        assert!(
            db.get_active_github_merge_intent(&task, &pr).unwrap().is_none(),
            "{reason}"
        );
        let stored_reason: Option<String> = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT last_dequeue_reason FROM merge_intents WHERE work_item_id = ?1",
                [&task],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_reason.as_deref(), Some(reason.as_str()), "{reason}");
        assert!(
            publisher.events.lock().await.iter().any(|(_, _, event)| event
                == if resolving {
                    "merge_conflict_resolution_requested"
                } else {
                    "github_merge_intent_dequeued"
                }),
            "{reason}"
        );
        if request_ends {
            assert!(db.active_merge_intent(&task, &pr).unwrap().is_none(), "{reason}");
            // The ended request owns the card's removal state, so the
            // task-level dequeue columns are cleared with it.
            let task_reason: Option<String> = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT github_dequeue_reason FROM tasks WHERE id = ?1",
                    [&task],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(task_reason, None, "{reason}");
            let ended = current.merge_intent.unwrap();
            assert_eq!(ended.status, "lapsed", "{reason}");
            assert_eq!(ended.reason.as_deref(), Some("removed_from_merge_queue"), "{reason}");
            assert!(ended.detail.unwrap().contains(reason.as_str()), "{reason}");
        } else {
            // A conflict eviction keeps the request standing, so the
            // task-level dequeue columns are the persisted removal state.
            let task_reason: Option<String> = db
                .connect()
                .unwrap()
                .query_row(
                    "SELECT github_dequeue_reason FROM tasks WHERE id = ?1",
                    [&task],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(task_reason.as_deref(), Some(reason.as_str()), "{reason}");
            let standing = db.active_merge_intent(&task, &pr).unwrap().unwrap();
            assert_eq!(standing.id, request.id, "{reason}");
        }
    }
}

fn output(success: bool, body: serde_json::Value) -> std::io::Result<std::process::Output> {
    Ok(std::process::Output {
        status: std::process::ExitStatus::from_raw(if success { 0 } else { 256 }),
        stdout: body.to_string().into_bytes(),
        stderr: if success {
            Vec::new()
        } else {
            b"gh: GraphQL error".to_vec()
        },
    })
}

fn queried(args: &[String]) -> Vec<(String, u64)> {
    assert_eq!(&args[..3], ["api", "graphql", "-f"]);
    let query = &args[3];
    query
        .match_indices("pullRequest(number: ")
        .map(|(at, prefix)| {
            let number: String = query[at + prefix.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            let alias_end = query[..at].rfind(':').unwrap();
            let alias_start = query[..alias_end].rfind(' ').unwrap() + 1;
            (query[alias_start..alias_end].to_owned(), number.parse().unwrap())
        })
        .collect()
}

fn timeline(number: u64, reason: &str) -> serde_json::Value {
    serde_json::json!({"timelineItems": {"nodes": [
        {"__typename": "PullRequestCommit", "commit": {"oid": format!("head-{number}")}},
        {"__typename": "RemovedFromMergeQueueEvent", "reason": reason,
         "createdAt": "2026-12-03T17:51:59Z",
         "beforeCommit": {"oid": format!("queue-{number}"), "parents": {"nodes": [{"oid": "base"}]}}}
    ]}})
}

// Model the observed GitHub response: oversized queries succeed but omit
// departures, whereas bounded queries include the authoritative timeline.
fn github(calls: Arc<StdMutex<Vec<Vec<u64>>>>, reason: &str) -> crate::probe::TestProbeRunner {
    let reason = reason.to_owned();
    Arc::new(move |args| {
        let prs = queried(&args);
        calls.lock().unwrap().push(prs.iter().map(|(_, n)| *n).collect());
        let complete = prs.len() <= 50;
        let nodes: serde_json::Map<_, _> = prs
            .into_iter()
            .map(|(alias, number)| {
                let mut node = timeline(number, &reason);
                if !complete {
                    node["timelineItems"]["nodes"].as_array_mut().unwrap().pop();
                }
                (alias, node)
            })
            .collect();
        Box::pin(async move { output(true, serde_json::json!({"data": {"repo0": nodes}})) })
    })
}

#[derive(Clone, Copy, Debug)]
enum QueueExitMergeEvidence {
    /// The PR is still open; the successful dequeue reason is not enough.
    Open,
    /// GitHub reports the PR itself as merged.
    MergedState,
    /// GitHub's lifecycle state lags, but the landed merge commit is present.
    MergeCommitOnly,
}

/// One queue-exit response with both the timeline and the lifecycle
/// projection the dequeue query now requests.
fn github_queue_exit_with_lifecycle(reason: &str, evidence: QueueExitMergeEvidence) -> crate::probe::TestProbeRunner {
    let reason = reason.to_owned();
    Arc::new(move |args| {
        let prs = queried(&args);
        let nodes: serde_json::Map<_, _> = prs
            .into_iter()
            .map(|(alias, number)| {
                let mut node = timeline(number, &reason);
                let (state, merged_at, merge_state_status) = match evidence {
                    QueueExitMergeEvidence::Open => ("OPEN", None, "CLEAN"),
                    QueueExitMergeEvidence::MergedState => ("MERGED", Some("2026-12-03T17:52:30Z"), "UNKNOWN"),
                    QueueExitMergeEvidence::MergeCommitOnly => ("OPEN", None, "CLEAN"),
                };
                let merge_commit = match evidence {
                    QueueExitMergeEvidence::Open => None,
                    QueueExitMergeEvidence::MergedState | QueueExitMergeEvidence::MergeCommitOnly => {
                        Some(format!("merge-{number}"))
                    }
                };
                node["state"] = serde_json::json!(state);
                node["mergedAt"] = merged_at
                    .map(|at| serde_json::json!(at))
                    .unwrap_or(serde_json::Value::Null);
                node["closedAt"] = serde_json::Value::Null;
                node["mergeable"] = serde_json::json!("MERGEABLE");
                node["mergeStateStatus"] = serde_json::json!(merge_state_status);
                node["baseRefOid"] = serde_json::json!("base-sha");
                node["headRefOid"] = serde_json::json!(format!("head-{number}"));
                node["headRefName"] = serde_json::json!("feature");
                node["baseRefName"] = serde_json::json!("main");
                node["repository"] = serde_json::json!({"defaultBranchRef": {"name": "main"}});
                node["mergeCommit"] = match merge_commit {
                    Some(oid) => serde_json::json!({"oid": oid}),
                    None => serde_json::Value::Null,
                };
                (alias, node)
            })
            .collect();
        Box::pin(async move { output(true, serde_json::json!({"data": {"repo0": nodes}})) })
    })
}

fn arm_merging_candidate(db: &WorkDb, task: &str, pr: &str, head: &str) {
    db.set_task_merge_queue_state(task, Some("queued"), Some("{}")).unwrap();
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(task.to_owned())
            .pr_url(pr.to_owned())
            .head_sha(head)
            .build(),
        "{}",
    )
    .unwrap();
    db.record_merge_intent(task, pr, Some(head)).unwrap();
    for table in ["github_merge_intents", "merge_intents"] {
        db.connect()
            .unwrap()
            .execute(
                &format!("UPDATE {table} SET created_at = '100' WHERE work_item_id = ?1"),
                [task],
            )
            .unwrap();
    }
}

fn queue_probe(pr: &str, state: PrLifecycleState, head: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr.to_owned())
        .state(state)
        .base_ref_oid("base-sha")
        .head_ref_oid(head)
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

async fn merged_event_count(publisher: &RecordingPublisher, task: &str) -> usize {
    publisher
        .events
        .lock()
        .await
        .iter()
        .filter(|(_, item_id, reason)| item_id == task && reason == "pr_merged")
        .count()
}

#[tokio::test]
async fn dequeue_batches_retain_late_events_and_deduplicate_urls() {
    let mut urls: Vec<_> = (1..=94).map(|n| format!("{PR_BASE}/{n}")).collect();
    urls.push(urls[0].clone());
    urls.push("invalid URL".to_owned());
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let events = TEST_DEQUEUE_RUNNER
        .scope(
            github(calls.clone(), "failed_checks"),
            fetch_merge_queue_dequeue_events_batch(&urls),
        )
        .await;
    assert_eq!(events.len(), 94);
    assert_eq!(events[&urls[93]][0].before_commit_oid.as_deref(), Some("queue-94"));
    assert_eq!(
        calls.lock().unwrap().iter().map(Vec::len).collect::<Vec<_>>(),
        [25, 25, 25, 19]
    );
    assert_eq!(
        calls.lock().unwrap().iter().flatten().copied().collect::<Vec<_>>(),
        (1..=94).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn dequeue_errors_preserve_successful_chunks_and_unaffected_siblings() {
    let urls: Vec<_> = (1..=76).map(|n| format!("{PR_BASE}/{n}")).collect();
    let runner: crate::probe::TestProbeRunner = Arc::new(|args| {
        let prs = queried(&args);
        let first = prs[0].1;
        let nodes: serde_json::Map<_, _> = prs
            .into_iter()
            .map(|(alias, n)| (alias, timeline(n, "failed_checks")))
            .collect();
        let mut body = serde_json::json!({"data": {"repo0": nodes}});
        if first == 26 {
            body["errors"] =
                serde_json::json!([{"message": "unavailable PR", "path": ["repo0", "pr0", "timelineItems"]}]);
        } else if first == 51 {
            body["errors"] = serde_json::json!([{"message": "query failed"}]);
        }
        Box::pin(async move { output(first != 26 && first != 51, body) })
    });
    let events = TEST_DEQUEUE_RUNNER
        .scope(runner, fetch_merge_queue_dequeue_events_batch(&urls))
        .await;
    assert_eq!(events.len(), 50);
    for n in [1, 25, 27, 50, 76] {
        assert_eq!(events[&format!("{PR_BASE}/{n}")].len(), 1);
    }
    for n in [26, 51, 75] {
        assert!(!events.contains_key(&format!("{PR_BASE}/{n}")));
    }
}

#[tokio::test]
async fn dequeue_rate_limit_stops_remaining_chunks_without_losing_observations() {
    let urls: Vec<_> = (1..=60).map(|n| format!("{PR_BASE}/{n}")).collect();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_runner = calls.clone();
    let runner: crate::probe::TestProbeRunner = Arc::new(move |args| {
        calls_for_runner.fetch_add(1, Ordering::SeqCst);
        let prs = queried(&args);
        let rejected = prs[0].1 > 25;
        let nodes: serde_json::Map<_, _> = prs
            .into_iter()
            .map(|(alias, n)| (alias, timeline(n, "failed_checks")))
            .collect();
        Box::pin(async move {
            let mut response = output(!rejected, serde_json::json!({"data": {"repo0": nodes}}))?;
            if rejected {
                response.stderr = b"API rate limit exceeded".to_vec();
            }
            Ok(response)
        })
    });
    let events = crate::poll_metrics::TEST_RATE_LIMIT_REMAINING
        .scope(std::sync::atomic::AtomicI64::new(i64::MAX), async {
            let events = TEST_DEQUEUE_RUNNER
                .scope(runner, fetch_merge_queue_dequeue_events_batch(&urls))
                .await;
            assert_eq!(rate_limit_throttle_factor(), 8.0);
            events
        })
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(events.len(), 25);
}

#[tokio::test]
async fn batched_github_dequeue_keeps_repairs_merging_and_routes_failure_or_withdrawal() {
    for (reason, budget) in [("failed_checks", 3), ("failed_checks", 0), ("manual_removal", 3)] {
        let (_dir, db) = open_db();
        let pr = format!("{PR_BASE}/94");
        let (product_id, task) = make_chore_in_review(&db, "Queue departure", &pr);
        let candidate = PendingMergeCheck {
            work_item_id: task.clone(),
            product_id,
            pr_url: pr.clone(),
        };
        let publisher = RecordingPublisher::default();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET ci_attempt_budget = ?2 WHERE id = ?1",
                rusqlite::params![task, budget],
            )
            .unwrap();
        db.record_github_merge_intent(
            crate::work::GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url(pr.clone())
                .head_sha("head-94")
                .build(),
            "{}",
        )
        .unwrap();
        let request = db.record_merge_intent(&task, &pr, Some("head-94")).unwrap();
        for table in ["github_merge_intents", "merge_intents"] {
            db.connect()
                .unwrap()
                .execute(
                    &format!("UPDATE {table} SET created_at = '100' WHERE work_item_id = ?1"),
                    [&task],
                )
                .unwrap();
        }
        // PR-head CI is green and GitHub no longer reports queue membership.
        // Until the timeline is read, the accepted submission preserves Merging.
        let probe = PrLifecycleProbe::builder()
            .url(pr.clone())
            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
            .head_ref_oid("head-94")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build();
        update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
        assert_eq!(card(&db, &task).merge_queue_state.as_deref(), Some("queued"));

        let urls: Vec<_> = (1..=94).map(|n| format!("{PR_BASE}/{n}")).collect();
        let events = TEST_DEQUEUE_RUNNER
            .scope(
                github(Arc::new(StdMutex::new(Vec::new())), reason),
                fetch_merge_queue_dequeue_events_batch(&urls),
            )
            .await;
        let failures = boss_github::parse_commit_statuses_for_failures(
            br#"{"statuses":[{
            "context":"buildkite/mono/bazel-build-test", "state":"failure",
            "target_url":"https://buildkite.com/flunge/mono/builds/31427#failed-job"
        }]}"#,
        );
        let mut outcome = SweepOutcome::default();
        for _ in 0..2 {
            clear_github_merge_intent_on_observed_dequeue(&db, &publisher, &candidate, &events).await;
            TEST_QUEUE_FAILURES
                .scope(
                    failures.clone(),
                    check_merge_queue_rebounce(
                        &db,
                        crate::queue_ci_contract::test_context(&publisher),
                        &candidate,
                        &events,
                        &mut outcome,
                    ),
                )
                .await;
        }
        // A later clean PR-head poll must not restore the stale queue submission.
        // A standing request stays in Merging while its CI repair runs.
        update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
        let card = card(&db, &task);
        assert_eq!(
            card.merge_queue_state.as_deref(),
            if budget > 0 && reason == "failed_checks" {
                Some("merge_requested")
            } else {
                None
            }
        );
        assert!(db.get_active_github_merge_intent(&task, &pr).unwrap().is_none());
        let revisions = db
            .list_revisions(&candidate.product_id, None, false, Some(&task))
            .unwrap();
        if budget == 0 {
            assert!(revisions.is_empty());
            assert_eq!(card.ci_attempts_used, 0);
            assert!(db.active_merge_intent(&task, &pr).unwrap().is_none());
            assert_eq!(card.merge_intent.unwrap().status, "needs_review");
        } else if reason == "failed_checks" {
            assert_eq!(
                revisions.len(),
                1,
                "replaying the dequeue must not spend another attempt"
            );
            assert_eq!(card.ci_attempts_used, 1);
            assert_eq!(card.ci_required_state.as_deref(), Some("fail"));
            let attempt = db.active_ci_remediation_for_work_item(&task).unwrap().unwrap();
            assert_eq!(attempt.before_commit_sha.as_deref(), Some("queue-94"));
            assert_eq!(attempt.revision_task_id.as_deref(), Some(revisions[0].id.as_str()));
            assert!(attempt.failed_checks.contains("buildkite/mono/bazel-build-test"));
            assert!(
                attempt
                    .failed_checks
                    .contains("https://buildkite.com/flunge/mono/builds/31427#failed-job")
            );
            assert_eq!(db.active_merge_intent(&task, &pr).unwrap().unwrap().id, request.id);
        } else {
            assert!(revisions.is_empty());
            assert_eq!(card.ci_attempts_used, 0);
            assert!(db.active_merge_intent(&task, &pr).unwrap().is_none());
            let ended = card.merge_intent.unwrap();
            assert_eq!(ended.status, "lapsed");
            assert_eq!(ended.reason.as_deref(), Some("removed_from_merge_queue"));
            assert!(ended.detail.is_some(), "the card must explain the departure");
        }
    }
}

#[tokio::test]
async fn successful_queue_exit_completes_merged_transition_in_same_pass() {
    for reason in MERGE_QUEUE_SUCCESS_REASONS {
        for evidence in [
            QueueExitMergeEvidence::MergedState,
            QueueExitMergeEvidence::MergeCommitOnly,
        ] {
            let (_dir, db) = open_db();
            let pr = format!("{PR_BASE}/94");
            let (product_id, task) = make_chore_in_review(&db, "Queue merge", &pr);
            let candidate = PendingMergeCheck {
                work_item_id: task.clone(),
                product_id,
                pr_url: pr.clone(),
            };
            arm_merging_candidate(&db, &task, &pr, "head-94");
            // A CI remediation that was active while the PR merged must be
            // abandoned by the canonical post-merge cleanup, proving the queue
            // exit used the poller's full on-merged path.
            db.insert_ci_remediation(crate::work::CiRemediationInsertInput {
                product_id: candidate.product_id.clone(),
                work_item_id: task.clone(),
                pr_url: pr.clone(),
                pr_number: 94,
                head_branch: "feature".to_owned(),
                head_sha_at_trigger: "mq:head-94".to_owned(),
                attempt_kind: "fix".to_owned(),
                consumes_budget: 1,
                failed_checks: "[]".to_owned(),
                failure_kind: "merge_queue_rebounce".to_owned(),
                before_commit_sha: Some("queue-94".to_owned()),
            })
            .unwrap()
            .expect("queue remediation fixture");
            let publisher = Arc::new(RecordingPublisher::default());
            let mut outcome = SweepOutcome::default();
            let runner = github_queue_exit_with_lifecycle(reason, evidence);
            TEST_DEQUEUE_RUNNER
                .scope(runner, async {
                    run_merge_queue_rebounce_pass(
                        &db,
                        publisher.as_ref(),
                        std::slice::from_ref(&candidate),
                        &[],
                        None,
                        &mut outcome,
                    )
                    .await;
                })
                .await;

            assert_eq!(outcome.merged, 1, "{reason} {evidence:?}");
            let current = card(&db, &task);
            assert_eq!(current.status, TaskStatus::Done, "{reason} {evidence:?}");
            assert_eq!(current.merge_queue_state, None, "{reason} {evidence:?}");
            assert!(
                db.get_active_github_merge_intent(&task, &pr).unwrap().is_none(),
                "{reason} {evidence:?}"
            );
            assert!(
                db.active_merge_intent(&task, &pr).unwrap().is_none(),
                "{reason} {evidence:?}"
            );
            assert!(
                db.active_ci_remediation_for_work_item(&task).unwrap().is_none(),
                "{reason} {evidence:?}: the canonical post-merge cleanup must run"
            );
            let events = publisher.events.lock().await;
            assert!(
                events
                    .iter()
                    .any(|(_, item_id, event)| item_id == &task && event == "pr_merged"),
                "{reason} {evidence:?}"
            );
            assert!(
                events
                    .iter()
                    .all(|(_, _, event)| event != "github_merge_intent_dequeued"),
                "{reason} {evidence:?}: a successful queue exit must not alarm as a removal"
            );
        }
    }
}

#[tokio::test]
async fn queue_exit_with_unknown_merge_stays_merging_then_completes_on_later_poll() {
    let (_dir, db) = open_db();
    let pr = format!("{PR_BASE}/94");
    let (product_id, task) = make_chore_in_review(&db, "Queue merge", &pr);
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id,
        pr_url: pr.clone(),
    };
    arm_merging_candidate(&db, &task, &pr, "head-94");
    let publisher = Arc::new(RecordingPublisher::default());
    let mut outcome = SweepOutcome::default();
    let runner = github_queue_exit_with_lifecycle("merged", QueueExitMergeEvidence::Open);
    TEST_DEQUEUE_RUNNER
        .scope(runner, async {
            run_merge_queue_rebounce_pass(
                &db,
                publisher.as_ref(),
                std::slice::from_ref(&candidate),
                &[],
                None,
                &mut outcome,
            )
            .await;
        })
        .await;

    let current = card(&db, &task);
    assert_eq!(outcome.merged, 0);
    assert_eq!(current.status, TaskStatus::InReview);
    assert_eq!(
        current.merge_queue_state.as_deref(),
        Some("queued"),
        "an unresolved successful exit must preserve the neutral Merging lane"
    );
    assert!(db.get_active_github_merge_intent(&task, &pr).unwrap().is_some());
    assert!(db.active_merge_intent(&task, &pr).unwrap().is_some());
    assert!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .all(|(_, _, reason)| reason != "github_merge_intent_dequeued")
    );

    // The merge arrives on the next lifecycle poll; the existing poller path
    // completes it, and the queue-exit handler must not have queued a removal.
    let mut merged = queue_probe(&pr, PrLifecycleState::Merged, "head-94");
    merged.merge_commit_oid = Some("merge-94".to_owned());
    let probe = StubProbe::new();
    probe.set_probe(&pr, merged);
    let no_queue_events: HashMap<String, Vec<MergeQueueDequeueEvent>> = HashMap::new();
    let later = TEST_DEQUEUE_EVENTS
        .scope(
            no_queue_events,
            run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None),
        )
        .await;
    assert_eq!(later.merged, 1);
    let current = card(&db, &task);
    assert_eq!(current.status, TaskStatus::Done);
    assert_eq!(current.merge_queue_state, None);
}

#[tokio::test]
async fn genuine_queue_removal_still_leaves_merging_with_alarm() {
    let (_dir, db) = open_db();
    let pr = format!("{PR_BASE}/94");
    let (product_id, task) = make_chore_in_review(&db, "Queue departure", &pr);
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id,
        pr_url: pr.clone(),
    };
    arm_merging_candidate(&db, &task, &pr, "head-94");
    let publisher = Arc::new(RecordingPublisher::default());
    let mut open = queue_probe(&pr, PrLifecycleState::Open(OpenPrStatus::clean()), "head-94");
    open.in_merge_queue = true;
    update_pr_poll_state(&db, publisher.as_ref(), &candidate, &open, None, "test").await;
    assert_eq!(card(&db, &task).merge_queue_state.as_deref(), Some("queued"));

    let mut outcome = SweepOutcome::default();
    let runner = github_queue_exit_with_lifecycle("manual_removal", QueueExitMergeEvidence::Open);
    TEST_DEQUEUE_RUNNER
        .scope(runner, async {
            run_merge_queue_rebounce_pass(
                &db,
                publisher.as_ref(),
                std::slice::from_ref(&candidate),
                &[],
                None,
                &mut outcome,
            )
            .await;
        })
        .await;

    assert_eq!(outcome.merged, 0);
    let current = card(&db, &task);
    assert_eq!(current.status, TaskStatus::InReview);
    assert_eq!(current.merge_queue_state, None);
    assert!(db.get_active_github_merge_intent(&task, &pr).unwrap().is_none());
    assert!(db.active_merge_intent(&task, &pr).unwrap().is_none());
    let ended = current.merge_intent.unwrap();
    assert_eq!(ended.status, "lapsed");
    assert_eq!(ended.reason.as_deref(), Some("removed_from_merge_queue"));
    assert!(ended.detail.unwrap().contains("manual_removal"));
    assert!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .any(|(_, _, reason)| reason == "github_merge_intent_dequeued"),
        "a genuine removal must keep the dequeue alarm"
    );
}

#[tokio::test]
async fn merged_queue_exit_is_idempotent_when_poller_later_sees_same_merge() {
    let (_dir, db) = open_db();
    let pr = format!("{PR_BASE}/94");
    let (product_id, task) = make_chore_in_review(&db, "Queue merge", &pr);
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id,
        pr_url: pr.clone(),
    };
    arm_merging_candidate(&db, &task, &pr, "head-94");
    let publisher = Arc::new(RecordingPublisher::default());
    let mut outcome = SweepOutcome::default();
    let runner = github_queue_exit_with_lifecycle("merged", QueueExitMergeEvidence::MergedState);
    TEST_DEQUEUE_RUNNER
        .scope(runner, async {
            for _ in 0..2 {
                run_merge_queue_rebounce_pass(
                    &db,
                    publisher.as_ref(),
                    std::slice::from_ref(&candidate),
                    &[],
                    None,
                    &mut outcome,
                )
                .await;
            }
        })
        .await;
    assert_eq!(outcome.merged, 1, "replaying the queue exit must not double-count");
    assert_eq!(merged_event_count(publisher.as_ref(), &task).await, 1);

    // A later lifecycle poll sees the same merge. The row is already done, so
    // the poller must not run a second merged transition.
    let mut merged = queue_probe(&pr, PrLifecycleState::Merged, "head-94");
    merged.merge_commit_oid = Some("merge-94".to_owned());
    let probe = StubProbe::new();
    probe.set_probe(&pr, merged);
    let later = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(later.merged, 0);
    assert_eq!(merged_event_count(publisher.as_ref(), &task).await, 1);
    assert_eq!(card(&db, &task).status, TaskStatus::Done);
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
                crate::reconcile_pr_on_demand(&db_old, &old_probe, &publisher_old, &candidate_old, None).await
            })
            .await
    });
    started.notified().await;

    let db_new = db.clone();
    let publisher_new = RecordingPublisher::default();
    let new_join = tokio::spawn(async move {
        crate::merge_queue::TEST_DEQUEUE_EVENTS
            .scope(std::collections::HashMap::new(), async {
                crate::reconcile_pr_on_demand(&db_new, new_probe.as_ref(), &publisher_new, &candidate, None).await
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
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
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
                let head_generations =
                    crate::pass::snapshot_head_observation_generations(&db_old, std::iter::once(&candidate_old));
                let results = old_probe.probe_batch(&urls).await;
                crate::sweep::sweep_one(
                    &db_old,
                    &results,
                    crate::sweep::ProbeObservationContext {
                        source_observation_sequences: &sequences,
                        head_observation_generations: &head_generations,
                    },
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
                crate::reconcile_pr_on_demand(&db_new, new_probe.as_ref(), &publisher_new, &candidate, None).await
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
