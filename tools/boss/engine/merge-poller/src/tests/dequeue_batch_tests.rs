use super::*;
use crate::merge_queue::{TEST_DEQUEUE_RUNNER, TEST_QUEUE_FAILURES};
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
        assert!(current.merge_queue_state.is_none(), "{reason}");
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
            publisher
                .events
                .lock()
                .await
                .iter()
                .any(|(_, _, event)| event == "github_merge_intent_dequeued"),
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
async fn batched_github_dequeue_leaves_merging_and_routes_failure_or_withdrawal() {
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
        // A later clean PR-head poll must not restore the stale Merging state.
        update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
        let card = card(&db, &task);
        assert!(card.merge_queue_state.is_none());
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
