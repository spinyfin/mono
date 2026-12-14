use super::*;
use crate::shared_ci::probe_full_batch;
use crate::work::{TaskStatus, WorkItem};
use boss_observation_contracts::ci_observations::{
    CI_FRESHNESS, CiCompleteness, CiObservations, CiReading, MAX_CI_INTERVAL, MIN_CI_INTERVAL,
};

const PR: &str = "https://github.com/foo/bar/pull/18";

#[tokio::test]
async fn targeted_reconcile_services_worker_only_interests_without_duplicate_fetches() {
    let (_dir, db) = open_db();
    let service = CiObservations::default();
    let interest = service.subscribe(PR);
    let upstream = StubProbe::new();
    upstream.set_probe(PR, observed("head", "SUCCESS"));
    let probe = CiObservationProbe::new(upstream.clone(), service);
    let publisher = RecordingPublisher::default();
    for _ in 0..2 {
        reconcile_batch(&db, &probe, &publisher, None, None, None, &[PR.to_owned()]).await;
    }
    assert_eq!(upstream.call_count(PR), 1);
    assert!(read(&interest, "head").result.as_ref().unwrap().settled());
}

#[tokio::test]
async fn old_fetch_cannot_replace_a_completed_new_head_observation() {
    let service = CiObservations::default();
    let interest = service.subscribe(PR);
    let old = service.claim(PR).unwrap();
    service.announce_head(PR, "new");
    assert!(service.claim(PR).unwrap().publish(&Ok(observed("new", "SUCCESS"))));
    assert!(!old.publish(&Ok(observed("old", "SUCCESS"))));
    assert_eq!(interest.current("old"), CiReading::Pending);
    assert!(read(&interest, "new").result.as_ref().unwrap().settled());
}

fn observed(head: &str, conclusion: &str) -> PrLifecycleProbe {
    observed_at(PR, head, conclusion)
}

fn observed_at(url: &str, head: &str, conclusion: &str) -> PrLifecycleProbe {
    crate::probe::parse_probe_json(
        url,
        &serde_json::json!({
            "state": "OPEN", "headRefOid": head, "baseRefName": "main", "defaultBranch": "main",
            "ciRollupComplete": true, "mergeable": "MERGEABLE",
            "statusCheckRollup": [{"name": "build", "status": "COMPLETED", "conclusion": conclusion,
                "detailsUrl": "https://buildkite.com/org/repo/builds/12"}],
        })
        .to_string(),
        None,
    )
    .unwrap()
}

fn read(
    interest: &boss_observation_contracts::ci_observations::CiInterest,
    head: &str,
) -> Arc<boss_observation_contracts::ci_observations::CiObservation> {
    match interest.current(head) {
        CiReading::Observed(observation) => observation,
        other => panic!("expected observation, got {other:?}"),
    }
}

struct DelayedProbe {
    calls: AtomicUsize,
    started: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

#[async_trait]
impl MergeProbe for DelayedProbe {
    async fn probe(&self, _: &str) -> Result<PrLifecycleProbe> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Ok(observed(if call == 0 { "old" } else { "new" }, "SUCCESS"))
    }
}

fn delayed() -> Arc<DelayedProbe> {
    Arc::new(DelayedProbe {
        calls: AtomicUsize::new(0),
        started: tokio::sync::Semaphore::new(0),
        release: tokio::sync::Semaphore::new(0),
    })
}

#[tokio::test]
async fn concurrent_consumers_and_overlapping_passes_share_one_fetch() {
    let service = CiObservations::default();
    let (mut first, mut second) = tokio::join!(async { service.subscribe(PR) }, async { service.subscribe(PR) });
    let upstream = delayed();
    let probe = Arc::new(CiObservationProbe::new(upstream.clone(), service.clone()));
    let fetching = tokio::spawn({
        let probe = probe.clone();
        async move { probe_full_batch(probe.as_ref(), &[PR.to_owned()]).await }
    });
    upstream.started.acquire().await.unwrap().forget();
    assert!(probe_full_batch(probe.as_ref(), &[PR.to_owned()]).await.is_empty());
    upstream.release.add_permits(1);
    assert!(fetching.await.unwrap()[PR].is_ok());
    tokio::try_join!(first.changed(), second.changed()).unwrap();
    let a = read(&first, "old");
    let b = read(&second, "old");
    assert!(Arc::ptr_eq(&a, &b));
    assert!(a.result.as_ref().unwrap().settled());
    assert_eq!(
        a.result.as_ref().unwrap().checks[0].details_url.as_deref(),
        Some("https://buildkite.com/org/repo/builds/12")
    );
    assert!(service.claim(PR).is_none());
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn old_fetch_finishing_after_announced_head_cannot_publish_or_write_lifecycle() {
    let service = CiObservations::default();
    let interest = service.subscribe(PR);
    let upstream = delayed();
    let probe = Arc::new(CiObservationProbe::new(upstream.clone(), service.clone()));
    let old = tokio::spawn({
        let probe = probe.clone();
        async move { probe_full_batch(probe.as_ref(), &[PR.to_owned()]).await }
    });
    upstream.started.acquire().await.unwrap().forget();
    service.announce_head(PR, "new");
    upstream.release.add_permits(2);
    assert!(old.await.unwrap().is_empty());
    assert_eq!(interest.current("old"), CiReading::Pending);
    probe_full_batch(probe.as_ref(), &[PR.to_owned()]).await;
    assert!(read(&interest, "new").result.as_ref().unwrap().settled());
    assert_eq!(interest.current("old"), CiReading::Pending);
    assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn long_running_checks_back_off_with_a_bound_and_progress_resets_cadence() {
    let service = CiObservations::default();
    let interest = service.subscribe(PR);
    let upstream = StubProbe::new();
    upstream.set_probe(PR, observed("head", ""));
    let probe = CiObservationProbe::new(upstream.clone(), service.clone());
    for interval in [30, 60, 120, 240, 240] {
        probe_full_batch(&probe, &[PR.to_owned()]).await;
        let wait = service.next_due().unwrap() - tokio::time::Instant::now();
        assert_eq!(wait, Duration::from_secs(interval));
        assert!(wait <= MAX_CI_INTERVAL);
        assert!(!read(&interest, "head").result.as_ref().unwrap().settled());
        tokio::time::advance(wait - Duration::from_secs(1)).await;
        assert!(service.claim(PR).is_none(), "cadence still owns the next publish");
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    upstream.set_probe(PR, observed("head", "SUCCESS"));
    probe_full_batch(&probe, &[PR.to_owned()]).await;
    assert!(read(&interest, "head").result.as_ref().unwrap().settled());
    assert_eq!(
        service.next_due().unwrap() - tokio::time::Instant::now(),
        MIN_CI_INTERVAL
    );
    assert_eq!(upstream.call_count(PR), 6);
    service.announce_head(PR, "next");
    assert_eq!(interest.current("head"), CiReading::Pending);
    assert_eq!(service.next_due().unwrap(), tokio::time::Instant::now());
}

#[tokio::test(start_paused = true)]
async fn freshness_errors_missing_data_and_cancelled_fetches_never_replay_green() {
    let service = CiObservations::default();
    let interest = service.subscribe(PR);
    service.announce_head(PR, "head");
    service.claim(PR).unwrap().publish(&Ok(observed("head", "SUCCESS")));
    tokio::time::advance(CI_FRESHNESS).await;
    assert_eq!(interest.current("head"), CiReading::Stale);
    service
        .claim(PR)
        .unwrap()
        .publish(&Err("GitHub API rate limit exceeded".to_owned()));
    assert_eq!(
        read(&interest, "head").result,
        Err("GitHub API rate limit exceeded".to_owned())
    );
    tokio::time::advance(MIN_CI_INTERVAL).await;
    drop(service.claim(PR).unwrap());
    assert!(
        read(&interest, "head")
            .result
            .as_ref()
            .unwrap_err()
            .contains("cancelled")
    );
    tokio::time::advance(MIN_CI_INTERVAL).await;
    let mut missing = observed("head", "SUCCESS");
    missing.ci_checks = None;
    service.claim(PR).unwrap().publish(&Ok(missing));
    assert!(
        read(&interest, "head")
            .result
            .as_ref()
            .unwrap_err()
            .contains("omitted check")
    );
    drop(interest);
    assert!(service.interested_urls().is_empty());
}

#[tokio::test]
async fn missing_batch_entry_is_published_as_an_error() {
    struct Empty;
    #[async_trait]
    impl MergeProbe for Empty {
        async fn probe(&self, _: &str) -> Result<PrLifecycleProbe> {
            unreachable!()
        }
        async fn probe_batch(&self, _: &[String]) -> HashMap<String, Result<PrLifecycleProbe, String>> {
            HashMap::new()
        }
    }
    let service = CiObservations::default();
    let interest = service.subscribe(PR);
    let probe = CiObservationProbe::new(Arc::new(Empty), service);
    probe_full_batch(&probe, &[PR.to_owned()]).await;
    assert_eq!(
        read(&interest, "head").result,
        Err("CI batch omitted requested PR".to_owned())
    );
}

#[test]
fn missing_and_incomplete_rollups_keep_diagnostics_without_authorizing_success() {
    for rollup in [
        serde_json::Value::Null,
        serde_json::json!([]),
        serde_json::json!([{"name":"build", "conclusion":"SUCCESS"}]),
    ] {
        let probe = crate::probe::parse_probe_json(
            PR,
            &serde_json::json!({"state":"OPEN", "headRefOid":"head",
            "statusCheckRollup":rollup, "ciRollupComplete":false})
            .to_string(),
            None,
        )
        .unwrap();
        let checks = probe.ci_checks.unwrap();
        assert_ne!(checks.completeness, CiCompleteness::Complete);
        assert!(!checks.settled());
        assert_eq!(checks.required_status, OpenPrCiStatus::InFlight);
    }
}

#[test]
fn truncated_rollup_and_missing_pagination_cannot_hide_a_check_beyond_the_page() {
    let mut node = serde_json::json!({
        "state":"OPEN", "headRefOid":"head", "commits":{"nodes":[{"commit":{
            "oid":"head", "statusCheckRollup":{"contexts":{
                "totalCount":2, "pageInfo":{"hasNextPage":true},
                "nodes":[{"name":"visible", "conclusion":"SUCCESS", "detailsUrl":"https://example.test/visible"}]
            }}
        }}]}
    });
    for (total, has_more) in [(2, true), (2, false), (1, true)] {
        let contexts = &mut node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
        contexts["totalCount"] = total.into();
        contexts["pageInfo"]["hasNextPage"] = has_more.into();
        let flat = crate::probe::flatten_batched_pr_node(&node);
        let checks = crate::probe::parse_probe_json(PR, &flat.to_string(), None)
            .unwrap()
            .ci_checks
            .unwrap();
        assert_eq!(checks.checks[0].name, "visible");
        assert_eq!(
            checks.checks[0].details_url.as_deref(),
            Some("https://example.test/visible")
        );
        assert!(!checks.settled());
        assert_eq!(checks.required_status, OpenPrCiStatus::InFlight);
    }
    node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["pageInfo"]["hasNextPage"] = false.into();
    let flat = crate::probe::flatten_batched_pr_node(&node);
    assert!(
        crate::probe::parse_probe_json(PR, &flat.to_string(), None)
            .unwrap()
            .ci_checks
            .unwrap()
            .settled()
    );
}

#[test]
fn retains_failures_pending_optional_and_human_checks_using_existing_classification() {
    use boss_observation_contracts::ci_observations::CheckRole;
    let url = "https://github.com/linkedin-eng/repo/pull/18";
    let root = serde_json::json!({"state":"OPEN", "headRefOid":"head", "ciRollupComplete":true,
    "statusCheckRollup":[
        {"name":"build", "conclusion":"FAILURE", "detailsUrl":"https://example.test/failure"},
        {"name":"tests", "status":"IN_PROGRESS", "conclusion":null},
        {"name":"optional", "isRequired":false, "conclusion":"SKIPPED"},
        {"context":"Owner Approval", "state":"PENDING", "targetUrl":"https://example.test/approval"},
        {"name":"Trunk Merge Queue (main)", "conclusion":"FAILURE"}
    ]});
    let checks = crate::probe::parse_probe_json(url, &root.to_string(), None)
        .unwrap()
        .ci_checks
        .unwrap();
    assert!(matches!(checks.required_status, OpenPrCiStatus::Failing { ref failures } if failures[0].name == "build"));
    assert!(!checks.settled());
    let approval = checks.checks.iter().find(|c| c.name == "Owner Approval").unwrap();
    assert_eq!(approval.role, CheckRole::Review);
    assert_eq!(approval.details_url.as_deref(), Some("https://example.test/approval"));
    let optional = checks.checks.iter().find(|c| c.name == "optional").unwrap();
    assert!(!optional.required);
    assert_eq!(optional.conclusion.as_deref(), Some("SKIPPED"));
    assert_eq!(optional.verdict, boss_github::LeafVerdict::Pass);
}

#[test]
fn empty_details_url_falls_back_to_target_url() {
    let root = serde_json::json!({"state":"OPEN", "headRefOid":"head", "ciRollupComplete":true,
    "statusCheckRollup":[
        {"name":"build", "conclusion":"SUCCESS", "detailsUrl":"", "targetUrl":"https://example.test/target"}
    ]});
    let checks = crate::probe::parse_probe_json(PR, &root.to_string(), None)
        .unwrap()
        .ci_checks
        .unwrap();
    assert_eq!(
        checks.checks[0].details_url.as_deref(),
        Some("https://example.test/target")
    );
}

#[tokio::test(start_paused = true)]
async fn late_consumer_does_not_reset_backoff_or_an_announced_newer_head() {
    let service = CiObservations::default();
    let first = service.subscribe(PR);
    service.announce_head(PR, "head");
    service.claim(PR).unwrap().publish(&Ok(observed("head", "")));
    tokio::time::advance(MIN_CI_INTERVAL).await;
    service.claim(PR).unwrap().publish(&Ok(observed("head", "")));
    let due = service.next_due();
    let second = service.subscribe(PR);
    assert_eq!(service.next_due(), due);
    service.announce_head(PR, "new");
    let third = service.subscribe(PR);
    assert_eq!(first.current("head"), CiReading::Pending);
    assert_eq!(second.current("head"), CiReading::Pending);
    assert!(service.claim(PR).unwrap().publish(&Ok(observed("head", "SUCCESS"))));
    assert_eq!(third.current("head"), CiReading::Pending);
    tokio::time::advance(MIN_CI_INTERVAL).await;
    assert!(service.claim(PR).unwrap().publish(&Ok(observed("new", "SUCCESS"))));
    assert!(read(&third, "new").result.as_ref().unwrap().settled());
}

fn open_ci(url: &str, rollup: serde_json::Value, complete: bool) -> PrLifecycleProbe {
    crate::probe::parse_probe_json(
        url,
        &serde_json::json!({
            "state": "OPEN",
            "headRefOid": "head",
            "ciRollupComplete": complete,
            "mergeable": "MERGEABLE",
            "statusCheckRollup": rollup,
        })
        .to_string(),
        None,
    )
    .unwrap()
}

fn lifecycle_ci(probe: &PrLifecycleProbe) -> &OpenPrCiStatus {
    match &probe.state {
        PrLifecycleState::Open(OpenPrStatus { ci, .. }) => ci,
        other => panic!("expected Open, got {other:?}"),
    }
}

#[test]
fn review_or_queue_only_rollups_do_not_settle_until_a_ci_check_arrives() {
    use boss_observation_contracts::ci_observations::CheckRole;
    let url = "https://github.com/linkedin-eng/repo/pull/18";
    let review = serde_json::json!([{"context": "Owner Approval", "state": "SUCCESS"}]);
    let review_only = open_ci(url, review.clone(), true);
    assert_eq!(lifecycle_ci(&review_only), &OpenPrCiStatus::Clean);
    let checks = review_only.ci_checks.as_ref().unwrap();
    assert_eq!(checks.checks[0].role, CheckRole::Review);
    assert_eq!(checks.required_status, OpenPrCiStatus::InFlight);
    assert!(!checks.settled());

    let pending_review = open_ci(
        url,
        serde_json::json!([{"context": "Owner Approval", "state": "PENDING"}]),
        true,
    );
    assert!(!pending_review.ci_checks.as_ref().unwrap().settled());
    assert_eq!(
        pending_review.ci_checks.as_ref().unwrap().required_status,
        OpenPrCiStatus::InFlight
    );

    let queue = serde_json::json!([{"name": "Trunk Merge Queue (main)", "conclusion": "SUCCESS"}]);
    let queue_only = open_ci(PR, queue, true);
    assert_eq!(lifecycle_ci(&queue_only), &OpenPrCiStatus::Clean);
    let checks = queue_only.ci_checks.as_ref().unwrap();
    assert_eq!(checks.checks[0].role, CheckRole::MergeQueue);
    assert_eq!(checks.required_status, OpenPrCiStatus::InFlight);
    assert!(!checks.settled());

    let pending_queue = open_ci(
        PR,
        serde_json::json!([{"name": "Trunk Merge Queue (main)", "status": "IN_PROGRESS"}]),
        true,
    );
    assert!(!pending_queue.ci_checks.as_ref().unwrap().settled());

    let with_ci = open_ci(
        url,
        serde_json::json!([
            {"context": "Owner Approval", "state": "SUCCESS"},
            {"name": "build", "conclusion": "SUCCESS"}
        ]),
        true,
    );
    let checks = with_ci.ci_checks.as_ref().unwrap();
    assert_eq!(lifecycle_ci(&with_ci), &OpenPrCiStatus::Clean);
    assert_eq!(checks.required_status, OpenPrCiStatus::Clean);
    assert!(checks.settled());
}

#[tokio::test(start_paused = true)]
async fn targeted_reconcile_probes_a_lifecycle_candidate_even_when_its_ci_interest_is_not_due() {
    let (_dir, db) = open_db();
    let (_product, chore) = make_chore_in_review(&db, "C18", PR);
    let service = CiObservations::default();
    let _interest = service.subscribe(PR);
    let upstream = StubProbe::new();
    upstream.set_probe(PR, observed("head", "SUCCESS"));
    let probe = CiObservationProbe::new(upstream.clone(), service.clone());
    let publisher = RecordingPublisher::default();
    reconcile_batch(&db, &probe, &publisher, None, None, None, &[PR.to_owned()]).await;
    assert_eq!(upstream.call_count(PR), 1);
    assert!(service.claim(PR).is_none());

    upstream.set(PR, PrLifecycleState::Merged);
    reconcile_batch(&db, &probe, &publisher, None, None, None, &[PR.to_owned()]).await;
    assert_eq!(
        upstream.call_count(PR),
        2,
        "a not-due interest must not skip a targeted lifecycle probe"
    );
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn defer_due_prevents_an_unclaimed_interest_from_firing_immediately() {
    let service = CiObservations::default();
    let _interest = service.subscribe(PR);
    assert_eq!(service.next_due().unwrap(), tokio::time::Instant::now());
    assert_eq!(service.due_urls(), vec![PR.to_owned()]);
    service.defer_due();
    assert_eq!(
        service.next_due().unwrap() - tokio::time::Instant::now(),
        MIN_CI_INTERVAL
    );
    assert!(service.due_urls().is_empty());
    assert!(service.claim(PR).is_none());
    tokio::time::advance(MIN_CI_INTERVAL).await;
    assert_eq!(service.due_urls(), vec![PR.to_owned()]);
    assert!(service.claim(PR).is_some());
}
#[tokio::test]
async fn head_mismatch_preserves_lifecycle_and_external_merge() {
    let service = CiObservations::default();
    service.announce_head(PR, "published");
    let interest = service.subscribe(PR);
    let upstream = StubProbe::new();
    upstream.set_probe(PR, observed("external", "SUCCESS"));
    let probe = CiObservationProbe::new(upstream.clone(), service.clone());
    let result = probe_full_batch(&probe, &[PR.to_owned()]).await;
    assert_eq!(result[PR].as_ref().unwrap().head_ref_oid.as_deref(), Some("external"));
    assert_eq!(interest.current("published"), CiReading::Pending);
    let mut merged = observed("external", "SUCCESS");
    merged.state = PrLifecycleState::Merged;
    upstream.set_probe(PR, merged);
    let result = probe_full_batch(&probe, &[PR.to_owned()]).await;
    assert_eq!(result[PR].as_ref().unwrap().state, PrLifecycleState::Merged);
}

#[tokio::test(start_paused = true)]
async fn due_within_coalesces_staggered_interests_and_lets_them_be_claimed() {
    const OTHER: &str = "https://github.com/foo/bar/pull/20";
    let service = CiObservations::default();
    let _first = service.subscribe(PR);
    service.claim(PR).unwrap().publish(&Ok(observed("head", "")));
    tokio::time::advance(Duration::from_secs(5)).await;
    let _second = service.subscribe(OTHER);
    service
        .claim(OTHER)
        .unwrap()
        .publish(&Ok(observed_at(OTHER, "head", "")));
    tokio::time::advance(MIN_CI_INTERVAL - Duration::from_secs(5)).await;
    assert_eq!(service.due_urls(), vec![PR.to_owned()]);
    assert_eq!(
        service.due_within(crate::schedule::ADAPTIVE_COALESCE_WINDOW),
        vec![PR.to_owned(), OTHER.to_owned()]
    );
    assert!(service.claim(OTHER).is_some(), "coalesced interest is claimable now");
}

#[tokio::test(start_paused = true)]
async fn interest_wait_stretches_under_low_hourly_quota() {
    let service = CiObservations::default();
    let _interest = service.subscribe(PR);
    service.claim(PR).unwrap().publish(&Ok(observed("head", "SUCCESS")));
    assert_eq!(crate::shared_ci::interest_wait(&service), Some(MIN_CI_INTERVAL));
    crate::poll_metrics::TEST_RATE_LIMIT_REMAINING
        .scope(std::sync::atomic::AtomicI64::new(0), async {
            assert_eq!(
                crate::shared_ci::interest_wait(&service),
                Some(MIN_CI_INTERVAL.mul_f64(8.0))
            );
        })
        .await;
}

#[tokio::test]
async fn stranded_blocked_terminal_prs_retire_to_done_instead_of_polling_forever() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "Stranded terminal", Some("git@github.com:foo/bar.git"));
    let merged_url = "https://github.com/foo/bar/pull/901";
    let closed_url = "https://github.com/foo/bar/pull/902";
    let merged_chore = chore_in_review_for_product(&db, &product.id, "Merged stranded", merged_url);
    let closed_chore = chore_in_review_for_product(&db, &product.id, "Closed stranded", closed_url);

    // Put both rows into the `stranded_blocked` shape (`status = 'blocked'`,
    // `blocked_reason IS NULL`, remediation ownership row in `conflict_resolutions`).
    for (idx, (id, url, pr_num)) in [
        (&merged_chore, merged_url, 901_i64),
        (&closed_chore, closed_url, 902_i64),
    ]
    .into_iter()
    .enumerate()
    {
        db.update_work_item(
            id,
            crate::work::WorkItemPatch {
                status: Some("blocked".into()),
                blocked_reason: Some(String::new()),
                ..crate::work::WorkItemPatch::default()
            },
        )
        .unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions
                 (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch, status,
                  revision_task_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'feature', 'main', 'pending', ?3, '0')",
            rusqlite::params![format!("cr-term-{idx}"), &product.id, id, url, pr_num],
        )
        .unwrap();
    }
    assert_eq!(db.list_chores_stranded_blocked_remediation().unwrap().len(), 2);

    let probe = StubProbe::new();
    probe.set_with_base_head(merged_url, PrLifecycleState::Merged, "base-1", "head-1");
    probe.set(closed_url, PrLifecycleState::ClosedUnmerged);
    let publisher = RecordingPublisher::default();
    let state = PassState::default();

    let (outcome, _) = run_one_pass_tracked(
        &db,
        probe.as_ref(),
        &publisher,
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        Duration::MAX,
    )
    .await;
    assert_eq!(outcome.merged, 1);
    assert_eq!(outcome.closed_unmerged, 1);
    for id in [&merged_chore, &closed_chore] {
        match db.get_work_item(id).unwrap() {
            WorkItem::Chore(task) => assert_eq!(task.status, TaskStatus::Done),
            other => panic!("expected chore, got {other:?}"),
        }
    }

    // Second pass must ask about 0 PRs because both stranded rows retired!
    let calls_before = probe.call_count(merged_url) + probe.call_count(closed_url);
    run_one_pass_tracked(
        &db,
        probe.as_ref(),
        &publisher,
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        &state,
        Duration::MAX,
    )
    .await;
    assert_eq!(
        probe.call_count(merged_url) + probe.call_count(closed_url),
        calls_before,
        "retired stranded-blocked rows must not be polled again"
    );
}

#[test]
fn subscribed_ci_only_in_flight_prs_do_not_hold_duplicate_40s_adaptive_slots() {
    let service = CiObservations::default();
    let ci_sub_url = "https://github.com/foo/bar/pull/201";
    let unsub_ci_url = "https://github.com/foo/bar/pull/202";
    let conflict_sub_url = "https://github.com/foo/bar/pull/203";
    let merging_sub_url = "https://github.com/foo/bar/pull/204";

    let _sub1 = service.subscribe(ci_sub_url);
    let _sub2 = service.subscribe(conflict_sub_url);
    let _sub3 = service.subscribe(merging_sub_url);
    let probe = CiObservationProbe::new(StubProbe::new(), service);

    let in_flight_clean = |url: &str| {
        PrLifecycleProbe::builder()
            .url(url)
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::InFlight,
            }))
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build()
    };
    let in_flight_conflict = PrLifecycleProbe::builder()
        .url(conflict_sub_url)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Conflict,
            ci: OpenPrCiStatus::InFlight,
        }))
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();

    let results = HashMap::from([
        (ci_sub_url.to_owned(), Ok(in_flight_clean(ci_sub_url))),
        (unsub_ci_url.to_owned(), Ok(in_flight_clean(unsub_ci_url))),
        (conflict_sub_url.to_owned(), Ok(in_flight_conflict)),
        (merging_sub_url.to_owned(), Ok(in_flight_clean(merging_sub_url))),
    ]);
    let urls = vec![
        ci_sub_url.to_owned(),
        unsub_ci_url.to_owned(),
        conflict_sub_url.to_owned(),
        merging_sub_url.to_owned(),
    ];
    let merging_urls = std::collections::HashSet::from([merging_sub_url.to_owned()]);

    let observations = crate::pass::poll_observations_with_ci(&urls, &results, &probe, Some(&merging_urls));
    let mut schedule = crate::schedule::PrPollSchedule::default();
    let now = Instant::now();
    schedule.apply_sweep_observations(&observations, now, Duration::from_secs(60));

    // Only `ci_sub_url` is dropped from `PrPollSchedule` (it is already driven by
    // `CiObservations`'s 30s -> 240s exponential schedule); unsubscribed CI,
    // conflicted, and actively-merging PRs all keep their 40s Hot slots!
    assert_eq!(schedule.tracked(), 3);
    let due = schedule.drain_due_within(now + Duration::from_secs(45), Duration::ZERO);
    assert!(!due.contains(&ci_sub_url.to_owned()));
    assert!(due.contains(&unsub_ci_url.to_owned()));
    assert!(due.contains(&conflict_sub_url.to_owned()));
    assert!(due.contains(&merging_sub_url.to_owned()));
}

#[tokio::test(start_paused = true)]
async fn representative_85_pr_hour_benchmark_before_vs_after() {
    use std::os::unix::process::ExitStatusExt;

    #[derive(Default, Clone, Debug)]
    struct BucketStats {
        calls: u64,
        units: u64,
        hidden_cli_units: u64,
        errors: u64,
    }

    // Representative production workload: 85 tracked PRs across 1 hour (3,600s):
    // - Active product (`spinyfin/mono`, GitHub merge queue enabled): 59 PRs + 1 locked repo PR = 60 active PRs:
    //   - PRs 1..=41 (41 PRs): open, clean, green CI (`Cold`)
    //   - PRs 42..=47 (6 PRs): open, `InFlight` CI with active `CiObservations` worker subscriptions
    //     (PR 42 finishes CI at t = 195s to measure CI-completion detection latency)
    //   - PRs 48..=53 (6 PRs): open, `InFlight` CI without worker subscription (`Hot`)
    //   - PRs 54..=56 (3 PRs): open, in GitHub merge queue with active merge intent (`Hot`;
    //     PR 54 merges at t = 135s to measure merge-completion detection latency)
    //   - PR 57 (1 PR): force-deleted PR on `spinyfin/mono` (`NOT_FOUND` on `pullRequest`)
    //   - PR 58 (1 PR): `stranded_blocked` row whose PR already merged on GitHub
    //   - PR 59 (1 PR): `human_driven` row whose PR closed unmerged on GitHub (non-retiring)
    //   - PR 60 (1 PR): PR in `locked-org/secret` returning SAML `FORBIDDEN`
    // - Other/parked product (`spinyfin/archive`): 25 open PRs (PRs 61..=85, `Shallow` tier)
    let (_dir, db) = open_db();
    let mono = create_test_product_with_repo(&db, "Mono", Some("git@github.com:spinyfin/mono.git"));
    let locked = create_test_product_with_repo(&db, "Locked", Some("git@github.com:locked-org/secret.git"));
    let archive = create_test_product_with_repo(&db, "Archive", Some("git@github.com:spinyfin/archive.git"));

    let url_for = |n: u64| -> String {
        if n == 60 {
            "https://github.com/locked-org/secret/pull/60".to_owned()
        } else if n <= 59 {
            format!("https://github.com/spinyfin/mono/pull/{n}")
        } else {
            format!("https://github.com/spinyfin/archive/pull/{n}")
        }
    };

    let mut pr54_chore = String::new();
    for n in 1..=85_u64 {
        let prod_id = if n == 60 {
            &locked.id
        } else if n <= 59 {
            &mono.id
        } else {
            &archive.id
        };
        let chore_id = chore_in_review_for_product(&db, prod_id, &format!("Card {n}"), &url_for(n));
        if (54..=56).contains(&n) {
            db.record_merge_intent(&chore_id, &url_for(n), Some(&format!("head-{n}")))
                .unwrap();
            if n == 54 {
                pr54_chore = chore_id.clone();
            }
        } else if n == 58 {
            let conn = db.connect().unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = NULL WHERE id = ?1",
                [&chore_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conflict_resolutions
                     (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch, status,
                      revision_task_id, created_at)
                 VALUES ('cr-bench-58', ?1, ?2, ?3, 58, 'branch-58', 'main', 'pending', ?2, '0')",
                rusqlite::params![&mono.id, &chore_id, &url_for(n)],
            )
            .unwrap();
        } else if n == 59 {
            db.connect()
                .unwrap()
                .execute("UPDATE tasks SET human_driven = 1 WHERE id = ?1", [&chore_id])
                .unwrap();
        }
    }

    let start = tokio::time::Instant::now();
    let pr42_green_at = start + Duration::from_secs(195);
    let pr54_merged_at = start + Duration::from_secs(135);

    let after_stats: Arc<std::sync::Mutex<HashMap<(&'static str, &'static str), BucketStats>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let record_call = {
        let after_stats = after_stats.clone();
        move |subsystem: &'static str, api: &'static str, units: u64, is_err: bool| {
            let mut guard = after_stats.lock().unwrap();
            let entry = guard.entry((subsystem, api)).or_default();
            entry.calls += 1;
            entry.units += units;
            if is_err {
                entry.errors += 1;
            }
        }
    };

    // Parse aliased GraphQL queries (`repo0: repository(owner: "...", name: "...") { pr0: pullRequest(number: N) ... }`)
    // and return realistic GitHub GraphQL responses with accurate `rateLimit.cost`.
    type AliasedRepoQuery = (String, String, String, Vec<(String, u64)>);

    fn extract_aliased_repos_and_prs(query: &str) -> Vec<AliasedRepoQuery> {
        let mut out = Vec::new();
        let mut rest = query;
        while let Some(repo_pos) = rest.find(": repository(owner: \"") {
            let prefix = &rest[..repo_pos];
            let repo_alias = prefix.split_whitespace().last().unwrap_or("repo0").to_owned();
            let after_owner = &rest[repo_pos + ": repository(owner: \"".len()..];
            let owner_end = after_owner.find('"').unwrap();
            let owner = after_owner[..owner_end].to_owned();
            let after_name_key = &after_owner[owner_end + "\", name: \"".len()..];
            let name_end = after_name_key.find('"').unwrap();
            let repo = after_name_key[..name_end].to_owned();
            let block_start = after_name_key.find('{').unwrap();
            let mut depth = 0usize;
            let mut block_end = block_start;
            for (i, ch) in after_name_key[block_start..].char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            block_end = block_start + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let block = &after_name_key[block_start + 1..block_end];
            let mut prs = Vec::new();
            let mut b_rest = block;
            while let Some(pr_pos) = b_rest.find(": pullRequest(number: ") {
                let pr_prefix = &b_rest[..pr_pos];
                let pr_alias = pr_prefix.split_whitespace().last().unwrap_or("pr0").to_owned();
                let after_num = &b_rest[pr_pos + ": pullRequest(number: ".len()..];
                let num_end = after_num.find(')').unwrap();
                let number: u64 = after_num[..num_end].trim().parse().unwrap();
                prs.push((pr_alias, number));
                b_rest = &after_num[num_end + 1..];
            }
            out.push((repo_alias, owner, repo, prs));
            rest = &after_name_key[block_end + 1..];
        }
        out
    }

    let runner_record = record_call.clone();
    let probe_runner: crate::probe::TestProbeRunner = Arc::new(move |args| {
        let caller = boss_gh_telemetry::current_caller();
        let now = tokio::time::Instant::now();
        let record = runner_record.clone();
        Box::pin(async move {
            if args.first().map(String::as_str) == Some("pr") {
                record(caller, "cli", 0, false);
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: b"unexpected CLI fallback".to_vec(),
                });
            }
            let query_arg = args.iter().find_map(|a| a.strip_prefix("query=")).unwrap_or("");
            if query_arg.contains("mergeQueue(branch:") {
                let is_locked = args.iter().any(|a| a == "owner=locked-org");
                let cost = 1_u64;
                record(caller, "graphql", cost, is_locked);
                let body = if is_locked {
                    serde_json::json!({
                        "data": {
                            "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4800, "used": 200, "resetAt": "2026-12-13T22:00:00Z" },
                            "repository": null
                        },
                        "errors": [{ "type": "FORBIDDEN", "path": ["repository"], "message": "Resource protected by organization SAML enforcement." }]
                    })
                } else {
                    serde_json::json!({
                        "data": {
                            "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4800, "used": 200, "resetAt": "2026-12-13T22:00:00Z" },
                            "repository": { "mergeQueue": { "id": "MQ_mono" } }
                        }
                    })
                };
                return Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(if is_locked { 1 << 8 } else { 0 }),
                    stdout: body.to_string().into_bytes(),
                    stderr: Vec::new(),
                });
            }

            let is_full = query_arg.contains("statusCheckRollup");
            let grouped = extract_aliased_repos_and_prs(query_arg);
            let total_prs: usize = grouped.iter().map(|(_, _, _, prs)| prs.len()).sum();
            let cost = if is_full {
                ((4 * total_prs) / 100).max(1) as u64
            } else {
                1_u64
            };
            let mut data = serde_json::Map::new();
            data.insert(
                "rateLimit".to_owned(),
                serde_json::json!({ "cost": cost, "limit": 5000, "remaining": 4800, "used": 200, "resetAt": "2026-12-13T22:00:00Z" }),
            );
            let mut errors = Vec::new();
            for (repo_alias, owner, _repo, prs) in grouped {
                if owner == "locked-org" {
                    data.insert(repo_alias.clone(), serde_json::Value::Null);
                    errors.push(serde_json::json!({
                        "type": "FORBIDDEN",
                        "path": [repo_alias],
                        "message": "Resource protected by organization SAML enforcement."
                    }));
                    continue;
                }
                let mut repo_map = serde_json::Map::new();
                for (pr_alias, num) in prs {
                    if num == 57 {
                        repo_map.insert(pr_alias.clone(), serde_json::Value::Null);
                        errors.push(serde_json::json!({
                            "type": "NOT_FOUND",
                            "path": [repo_alias.clone(), pr_alias],
                            "message": "Could not resolve to a PullRequest with the number of 57."
                        }));
                        continue;
                    }
                    let merged = num == 58 || (num == 54 && now >= pr54_merged_at);
                    let closed_unmerged = num == 59;
                    let state = if merged {
                        "MERGED"
                    } else if closed_unmerged {
                        "CLOSED"
                    } else {
                        "OPEN"
                    };
                    let in_flight = (42..=53).contains(&num) && !(num == 42 && now >= pr42_green_at);
                    let in_queue = (54..=56).contains(&num) && !merged;
                    let check_node = if in_flight {
                        serde_json::json!({
                            "__typename": "CheckRun",
                            "name": "buildkite/mono/bazel-build-test",
                            "isRequired": true,
                            "status": "IN_PROGRESS",
                            "conclusion": null,
                            "detailsUrl": "https://buildkite.com/spinyfin/mono/builds/1"
                        })
                    } else {
                        serde_json::json!({
                            "__typename": "CheckRun",
                            "name": "buildkite/mono/bazel-build-test",
                            "isRequired": true,
                            "status": "COMPLETED",
                            "conclusion": "SUCCESS",
                            "detailsUrl": "https://buildkite.com/spinyfin/mono/builds/1"
                        })
                    };
                    let updated_at = if num == 54 && merged {
                        "2026-12-13T20:02:15Z"
                    } else if num == 42 && !in_flight {
                        "2026-12-13T20:03:15Z"
                    } else {
                        "2026-12-13T20:00:00Z"
                    };
                    let commits = serde_json::json!({ "nodes": [{ "commit": {
                        "oid": format!("head-{num}"),
                        "statusCheckRollup": { "contexts": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [check_node]
                        }}
                    }}]});
                    let queue_entry = if in_queue {
                        serde_json::json!({ "state": "AWAITING_CHECKS", "position": 1, "enqueuedAt": "2026-12-13T19:59:00Z" })
                    } else {
                        serde_json::Value::Null
                    };
                    let pr_node = serde_json::json!({
                        "repository": { "defaultBranchRef": { "name": "main" } },
                        "baseRef": { "target": { "oid": "base-main" } },
                        "state": state,
                        "mergedAt": if merged { serde_json::json!("2026-12-13T20:02:15Z") } else { serde_json::Value::Null },
                        "closedAt": if merged || closed_unmerged { serde_json::json!("2026-12-13T20:00:00Z") } else { serde_json::Value::Null },
                        "mergeable": "MERGEABLE",
                        "mergeStateStatus": "CLEAN",
                        "baseRefOid": "base-main",
                        "headRefOid": format!("head-{num}"),
                        "headRefName": format!("branch-{num}"),
                        "baseRefName": "main",
                        "labels": { "nodes": [] },
                        "reviewDecision": "APPROVED",
                        "reviews": { "nodes": [] },
                        "mergeQueueEntry": queue_entry,
                        "autoMergeRequest": serde_json::Value::Null,
                        "mergeCommit": if merged { serde_json::json!({ "oid": format!("merge-{num}") }) } else { serde_json::Value::Null },
                        "updatedAt": updated_at,
                        "commits": commits
                    });
                    repo_map.insert(pr_alias, pr_node);
                }
                data.insert(repo_alias, serde_json::Value::Object(repo_map));
            }
            let has_errors = !errors.is_empty();
            record(caller, "graphql", cost, has_errors);
            let mut root = serde_json::Map::new();
            root.insert("data".to_owned(), serde_json::Value::Object(data));
            if has_errors {
                root.insert("errors".to_owned(), serde_json::Value::Array(errors));
            }
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(if has_errors { 1 << 8 } else { 0 }),
                stdout: serde_json::Value::Object(root).to_string().into_bytes(),
                stderr: if has_errors {
                    b"gh: partial GraphQL errors\n".to_vec()
                } else {
                    Vec::new()
                },
            })
        })
    });

    let dequeue_record = record_call.clone();
    let dequeue_runner: crate::probe::TestProbeRunner = Arc::new(move |args| {
        let caller = boss_gh_telemetry::current_caller();
        let record = dequeue_record.clone();
        let query_arg = args.iter().find_map(|a| a.strip_prefix("query=")).unwrap_or("");
        let grouped = extract_aliased_repos_and_prs(query_arg);
        let total_prs: usize = grouped.iter().map(|(_, _, _, prs)| prs.len()).sum();
        let cost = ((21 * total_prs) / 100).max(1) as u64;
        Box::pin(async move {
            let mut data = serde_json::Map::new();
            data.insert(
                "rateLimit".to_owned(),
                serde_json::json!({ "cost": cost, "limit": 5000, "remaining": 4800, "used": 200, "resetAt": "2026-12-13T22:00:00Z" }),
            );
            for (repo_alias, _owner, _repo, prs) in grouped {
                let mut repo_map = serde_json::Map::new();
                for (pr_alias, num) in prs {
                    repo_map.insert(
                        pr_alias,
                        serde_json::json!({
                            "repository": { "defaultBranchRef": { "name": "main" } },
                            "state": "OPEN",
                            "mergedAt": null,
                            "closedAt": null,
                            "mergeable": "MERGEABLE",
                            "mergeStateStatus": "CLEAN",
                            "baseRefOid": "base-main",
                            "headRefOid": format!("head-{num}"),
                            "headRefName": format!("branch-{num}"),
                            "baseRefName": "main",
                            "mergeCommit": null,
                            "timelineItems": { "nodes": [] }
                        }),
                    );
                }
                data.insert(repo_alias, serde_json::Value::Object(repo_map));
            }
            record(caller, "graphql", cost, false);
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: serde_json::json!({ "data": data }).to_string().into_bytes(),
                stderr: Vec::new(),
            })
        })
    });

    let mut command_probe = CommandMergeProbe::new();
    command_probe.test_runner = Some(probe_runner);
    let command_probe = Arc::new(command_probe);
    let ci_service = CiObservations::default();
    let mut pr42_interest = Some(ci_service.subscribe(&url_for(42)));
    let _ongoing_ci_interests: Vec<_> = (43..=47).map(|n| ci_service.subscribe(&url_for(n))).collect();
    let probe = CiObservationProbe::new(command_probe.clone(), ci_service.clone());
    let publisher = RecordingPublisher::default();
    let state = PassState::default();
    state.set_active_products(Some(std::collections::HashSet::from([
        mono.id.clone(),
        locked.id.clone(),
    ])));
    let mut schedule = crate::schedule::PrPollSchedule::default();
    let sweep_interval = Duration::from_secs(60);

    let mut pr54_detected_at: Option<Duration> = None;
    let mut pr42_ci_settled_at: Option<Duration> = None;

    // Step through 3,600 seconds (1 hour) in 5-second virtual-clock ticks,
    // running full sweeps every 60s and coalesced adaptive + shared-CI wakes in between.
    crate::merge_queue::TEST_DEQUEUE_RUNNER
        .scope(dequeue_runner, async {
            for step in 0..=720_u64 {
                let now = tokio::time::Instant::now();
                let std_now = now.into_std();
                if step % 12 == 0 {
                    let (_, observations) = boss_gh_telemetry::scope(
                        boss_gh_telemetry::callers::MERGE_POLLER_SWEEP,
                        run_one_pass_tracked(
                            &db,
                            &probe,
                            &publisher,
                            SweepHandlers {
                                cube_client: None,
                                completion_handler: None,
                                host: None,
                                parked_ids: None,
                            },
                            &state,
                            Duration::from_secs(120),
                        ),
                    )
                    .await;
                    schedule.apply_sweep_observations(&observations, std_now, sweep_interval);
                } else {
                    let ci_is_due = ci_service.next_due().is_some_and(|at| at <= now);
                    let pr_is_due = schedule.next_due().is_some_and(|at| at <= std_now);
                    if ci_is_due || pr_is_due {
                        let mut due = ci_service.due_within(crate::schedule::ADAPTIVE_COALESCE_WINDOW);
                        for extra in schedule.drain_due_within(std_now, crate::schedule::ADAPTIVE_COALESCE_WINDOW) {
                            if !due.contains(&extra) {
                                due.push(extra);
                            }
                        }
                        if !due.is_empty() {
                            let (_, observations) = boss_gh_telemetry::scope(
                                boss_gh_telemetry::callers::MERGE_POLLER_ADAPTIVE,
                                crate::sweep::reconcile_batch_with_state(
                                    &db,
                                    &probe,
                                    &publisher,
                                    SweepHandlers {
                                        cube_client: None,
                                        completion_handler: None,
                                        host: None,
                                        parked_ids: None,
                                    },
                                    Some(&state),
                                    &due,
                                ),
                            )
                            .await;
                            ci_service.defer_due();
                            let after_now = tokio::time::Instant::now().into_std();
                            for (u, tier) in &observations {
                                schedule.reschedule(u, *tier, after_now, sweep_interval);
                            }
                        }
                    }
                }

                if pr54_detected_at.is_none()
                    && matches!(db.get_work_item(&pr54_chore).unwrap(), WorkItem::Chore(t) if t.status == TaskStatus::Done)
                {
                    pr54_detected_at = Some(tokio::time::Instant::now() - pr54_merged_at);
                }
                if pr42_ci_settled_at.is_none()
                    && pr42_interest
                        .as_ref()
                        .is_some_and(|i| matches!(i.current("head-42"), CiReading::Observed(ref obs) if obs.result.as_ref().is_ok_and(|c| c.settled())))
                {
                    pr42_ci_settled_at = Some(tokio::time::Instant::now() - pr42_green_at);
                    // Drop the subscriber handle once CI settles, matching a worker finishing its CI wait.
                    pr42_interest = None;
                }

                if step < 720 {
                    tokio::time::advance(Duration::from_secs(5)).await;
                    // Advance `std::time::Instant`-backed capability caches in lockstep with virtual time.
                    command_probe
                        .merge_queue_cache
                        .lock()
                        .unwrap()
                        .values_mut()
                        .for_each(|(_, at)| *at -= Duration::from_secs(5));
                    command_probe
                        .merge_queue_failure_backoff
                        .lock()
                        .unwrap()
                        .values_mut()
                        .for_each(|(until, _)| *until -= Duration::from_secs(5));
                }
            }
        })
        .await;

    // Post-#4819 `main` baseline simulation over the exact same 85-PR fixture and 3,600s virtual clock:
    // `#4819` already fixed the `StatusCheckRollupContext` union `isRequired` selection and rejected-query
    // bisection on `main`, so batched GraphQL queries execute without bisection. What remained on `main`
    // before this PR:
    // - Full sweeps every 60s: partial-batch `NOT_FOUND` (PR 57 on pass 0) and `FORBIDDEN` (PR 60 in
    //   `locked-org/secret` on every pass, with no per-URL backoff) make that chunk exit non-zero
    //   (where `GhCallTimer` dropped `rateLimit.cost`) and spawn per-PR `gh pr view` CLI fallbacks.
    // - PR 58 (`stranded_blocked` already merged) never retires, and PR 59 (`human_driven` closed
    //   unmerged) stays in `Full` every pass instead of demoting to `Shallow`.
    // - Adaptive wakes: uncoalesced 40s `PrPollSchedule` (`Hot` for all 15 active PRs:
    //   6 subscribed CI + 6 unsubscribed CI + 3 queued) AND separate `CiObservations` wakes
    //   (30s -> 60s -> 120s -> 240s while in-flight; 30s once PR 42 settles at t = 195s).
    // - `merge_poller.merge_queue`: queries all active mono `in_review` PRs on every full pass and
    //   every adaptive/CI batch without idle-unchanged throttling or non-merging CI-wake filtering.
    let mut before_sweep = BucketStats::default();
    let mut before_sweep_cli = BucketStats::default();
    let mut before_adaptive = BucketStats::default();
    let before_adaptive_cli = BucketStats::default();
    let mut before_mq = BucketStats::default();

    let mut before_pr54_merged_detected_at: Option<Duration> = None;
    let mut before_pr42_ci_settled_at: Option<Duration> = None;
    let mut before_pr57_retired = false;
    let mut before_next_adaptive_at: u64 = 40;
    let mut before_ci_interval: u64 = 30;
    let mut before_next_ci_at: u64 = 0;
    let mut before_pr42_settled = false;

    for step in 0..=720_u64 {
        let elapsed_secs = step * 5;
        let pr54_merged = elapsed_secs >= 135;
        let pr42_green = elapsed_secs >= 195;

        if step % 12 == 0 {
            let pass_idx = step / 12;
            let mut active_full: u64 = 60;
            if before_pr57_retired {
                active_full -= 1;
            }
            if before_pr54_merged_detected_at.is_some() {
                active_full -= 1;
            }
            // Chunk into 25-PR GraphQL batches (`((4 * chunk_len) / 100).max(1)` units/chunk).
            // The chunk carrying PR 60 (and PR 57 on pass 0) returns partial `errors` (non-zero exit,
            // previously unrecorded by `GhCallTimer`) and triggers per-PR `gh pr view` CLI fallbacks.
            let mut remaining = active_full;
            let mut pr57_in_pass = !before_pr57_retired;
            let mut pr60_in_pass = true;
            while remaining > 0 {
                let chunk_len = remaining.min(25);
                remaining -= chunk_len;
                let chunk_cost = ((4 * chunk_len) / 100).max(1);
                let mut cli_fallbacks = 0_u64;
                if pr60_in_pass && remaining == 0 {
                    cli_fallbacks += 1;
                    pr60_in_pass = false;
                }
                if pr57_in_pass && remaining == 0 {
                    cli_fallbacks += 1;
                    pr57_in_pass = false;
                }
                before_sweep.calls += 1;
                if cli_fallbacks > 0 {
                    before_sweep.errors += 1;
                    before_sweep.hidden_cli_units += chunk_cost;
                    before_sweep_cli.calls += cli_fallbacks;
                    before_sweep_cli.hidden_cli_units += cli_fallbacks;
                    before_sweep_cli.errors += cli_fallbacks;
                } else {
                    before_sweep.units += chunk_cost;
                }
            }
            before_pr57_retired = true;
            if pr54_merged && before_pr54_merged_detected_at.is_none() {
                before_pr54_merged_detected_at = Some(Duration::from_secs(elapsed_secs - 135));
            }
            // `CiObservationProbe` claims and publishes during a sweep only when `elapsed_secs >= due`.
            if elapsed_secs >= before_next_ci_at {
                if pr42_green && before_pr42_ci_settled_at.is_none() {
                    before_pr42_ci_settled_at = Some(Duration::from_secs(elapsed_secs - 195));
                    before_pr42_settled = true;
                }
                if pass_idx > 0 {
                    before_ci_interval = (before_ci_interval * 2).min(240);
                }
                before_next_ci_at = elapsed_secs + before_ci_interval;
            }
            // `spinyfin/mono` capability cached every 5m + 1 shallow batch for 25 archived PRs every 5m.
            if pass_idx % 5 == 0 {
                before_sweep.calls += 2;
                before_sweep.units += 2;
            }
            // Unthrottled dequeue timeline query for all active mono `in_review` PRs
            // (excluding PR 58 `stranded_blocked` and PR 60 `locked-org`).
            let mq_prs = active_full.saturating_sub(2);
            let mut mq_rem = mq_prs;
            while mq_rem > 0 {
                let c = mq_rem.min(25);
                mq_rem -= c;
                before_mq.calls += 1;
                before_mq.units += ((21 * c) / 100).max(1);
            }
        } else {
            // Uncoalesced `PrPollSchedule` Hot wake (40s) for all 15 Hot PRs (6 subscribed CI + 6 unsubscribed CI + 3 queued).
            // Note: `service.claim` only publishes to `CiObservations` when `elapsed_secs >= before_next_ci_at`.
            if elapsed_secs >= before_next_adaptive_at {
                let mut hot_count = 15_u64;
                if before_pr54_merged_detected_at.is_some() {
                    hot_count -= 1;
                }
                if before_pr42_settled {
                    hot_count -= 1;
                }
                let cost = ((4 * hot_count) / 100).max(1);
                before_adaptive.calls += 1;
                before_adaptive.units += cost;
                before_mq.calls += 1;
                before_mq.units += ((21 * hot_count) / 100).max(1);
                if pr54_merged && before_pr54_merged_detected_at.is_none() {
                    before_pr54_merged_detected_at = Some(Duration::from_secs(elapsed_secs - 135));
                }
                if elapsed_secs >= before_next_ci_at {
                    if pr42_green && before_pr42_ci_settled_at.is_none() {
                        before_pr42_ci_settled_at = Some(Duration::from_secs(elapsed_secs - 195));
                        before_pr42_settled = true;
                    }
                    before_ci_interval = (before_ci_interval * 2).min(240);
                    before_next_ci_at = elapsed_secs + before_ci_interval;
                }
                before_next_adaptive_at += 40;
            }
            // Separate uncoalesced `CiObservations` wake for due subscribed PRs (6 before PR 42 settles, 5 ongoing after).
            if elapsed_secs >= before_next_ci_at {
                let ci_count = if before_pr42_settled { 5_u64 } else { 6_u64 };
                let cost = ((4 * ci_count) / 100).max(1);
                before_adaptive.calls += 1;
                before_adaptive.units += cost;
                before_mq.calls += 1;
                before_mq.units += ((21 * ci_count) / 100).max(1);
                if pr42_green && before_pr42_ci_settled_at.is_none() {
                    before_pr42_ci_settled_at = Some(Duration::from_secs(elapsed_secs - 195));
                    before_pr42_settled = true;
                }
                before_ci_interval = (before_ci_interval * 2).min(240);
                before_next_ci_at = elapsed_secs + before_ci_interval;
            }
        }
    }

    let before_merge_latency = before_pr54_merged_detected_at.expect("before PR 54 merge detected");
    let before_ci_latency = before_pr42_ci_settled_at.expect("before PR 42 CI detected");

    let stats = after_stats.lock().unwrap().clone();
    let after_sweep = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_SWEEP, "graphql"))
        .cloned()
        .unwrap_or_default();
    let after_sweep_cli = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_SWEEP, "cli"))
        .cloned()
        .unwrap_or_default();
    let after_adaptive = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_ADAPTIVE, "graphql"))
        .cloned()
        .unwrap_or_default();
    let after_adaptive_cli = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_ADAPTIVE, "cli"))
        .cloned()
        .unwrap_or_default();
    let after_mq = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_MERGE_QUEUE, "graphql"))
        .cloned()
        .unwrap_or_default();

    let merge_latency = pr54_detected_at.expect("PR 54 merge must be detected");
    let ci_latency = pr42_ci_settled_at.expect("PR 42 CI completion must settle CiObservations");

    let pct = |errors: u64, calls: u64| -> f64 {
        if calls == 0 {
            0.0
        } else {
            (errors as f64) * 100.0 / (calls as f64)
        }
    };

    let before_total_units = before_sweep.units
        + before_sweep.hidden_cli_units
        + before_sweep_cli.hidden_cli_units
        + before_adaptive.units
        + before_adaptive_cli.hidden_cli_units
        + before_mq.units;
    let after_total_units = after_sweep.units + after_adaptive.units + after_mq.units;
    eprintln!(
        "\n=== 85-PR Representative 1-Hour Load Benchmark (Post-#4819 main vs After) ===\n\
         BEFORE (post-#4819 main):\n\
         - merge_poller.sweep (graphql): calls={}, recorded_units/hr={}, unrecorded_partial_units/hr={}, errors={} ({:.1}%)\n\
         - merge_poller.sweep (cli):     calls={}, hidden_graphql_units/hr={}, errors={} ({:.1}%)\n\
         - merge_poller.adaptive (gql):  calls={}, recorded_units/hr={}, errors={} ({:.1}%)\n\
         - merge_poller.adaptive (cli):  calls={}, hidden_graphql_units/hr={}, errors={} ({:.1}%)\n\
         - merge_poller.merge_queue:     calls={}, recorded_units/hr={}, errors={} ({:.1}%)\n\
         - TOTAL GraphQL units/hr (recorded + unrecorded/CLI): {}\n\
         - Detection latency: merge={}s (queued Hot PR 54), shared-CI={}s (subscribed PR 42)\n\
         AFTER:\n\
         - merge_poller.sweep (graphql): calls={}, units/hr={}, errors={} ({:.2}%)\n\
         - merge_poller.sweep (cli):     calls={}, units/hr=0, errors={} ({:.2}%)\n\
         - merge_poller.adaptive (gql):  calls={}, units/hr={}, errors={} ({:.2}%)\n\
         - merge_poller.adaptive (cli):  calls={}, units/hr=0, errors={} ({:.2}%)\n\
         - merge_poller.merge_queue:     calls={}, units/hr={}, errors={} ({:.2}%)\n\
         - TOTAL GraphQL units/hr: {}\n\
         - Detection latency: merge={}s (delta={}s), shared-CI={}s (delta={}s)\n",
        before_sweep.calls,
        before_sweep.units,
        before_sweep.hidden_cli_units,
        before_sweep.errors,
        pct(before_sweep.errors, before_sweep.calls),
        before_sweep_cli.calls,
        before_sweep_cli.hidden_cli_units,
        before_sweep_cli.errors,
        pct(before_sweep_cli.errors, before_sweep_cli.calls),
        before_adaptive.calls,
        before_adaptive.units,
        before_adaptive.errors,
        pct(before_adaptive.errors, before_adaptive.calls),
        before_adaptive_cli.calls,
        before_adaptive_cli.hidden_cli_units,
        before_adaptive_cli.errors,
        pct(before_adaptive_cli.errors, before_adaptive_cli.calls),
        before_mq.calls,
        before_mq.units,
        before_mq.errors,
        pct(before_mq.errors, before_mq.calls),
        before_total_units,
        before_merge_latency.as_secs(),
        before_ci_latency.as_secs(),
        after_sweep.calls,
        after_sweep.units,
        after_sweep.errors,
        pct(after_sweep.errors, after_sweep.calls),
        after_sweep_cli.calls,
        after_sweep_cli.errors,
        pct(after_sweep_cli.errors, after_sweep_cli.calls),
        after_adaptive.calls,
        after_adaptive.units,
        after_adaptive.errors,
        pct(after_adaptive.errors, after_adaptive.calls),
        after_adaptive_cli.calls,
        after_adaptive_cli.errors,
        pct(after_adaptive_cli.errors, after_adaptive_cli.calls),
        after_mq.calls,
        after_mq.units,
        after_mq.errors,
        pct(after_mq.errors, after_mq.calls),
        after_total_units,
        merge_latency.as_secs(),
        merge_latency.as_secs() as i64 - before_merge_latency.as_secs() as i64,
        ci_latency.as_secs(),
        ci_latency.as_secs() as i64 - before_ci_latency.as_secs() as i64,
    );

    assert_eq!(
        after_sweep_cli.calls, 0,
        "zero CLI fallbacks on partial or healthy GraphQL batches"
    );
    assert_eq!(after_adaptive_cli.calls, 0, "zero adaptive CLI fallbacks");
    assert_eq!(after_adaptive.errors, 0, "zero adaptive GraphQL errors");
    // PR 57 (`NOT_FOUND`) retires on pass 1 (1 partial-batch error); PR 60 (`FORBIDDEN`) backs off
    // exponentially 5m -> 10m -> 20m -> 40m -> 60m (~4-5 batch checks across 1h).
    assert!(
        after_sweep.errors <= 12,
        "expected <= 12 backed-off partial-batch errors across 1h, got {}",
        after_sweep.errors
    );
    assert!(
        after_total_units * 2 < before_total_units,
        "expected >50% further GraphQL quota reduction on top of #4819: before={before_total_units}, after={after_total_units}"
    );
    assert!(
        merge_latency <= before_merge_latency,
        "after merge detection ({merge_latency:?}) must not regress vs before ({before_merge_latency:?})"
    );
    assert!(
        ci_latency <= before_ci_latency,
        "after CI detection ({ci_latency:?}) must not regress vs before ({before_ci_latency:?})"
    );
}

/// Shared-CI and adaptive `reconcile_batch_with_state` wakes honour `PassState`
/// probe backoff and record new failures so an inaccessible PR with a live
/// `CiObservations` subscriber is not probed every 30s-240s during its 5m-60m
/// permanent backoff window.
#[tokio::test(start_paused = true)]
async fn shared_ci_reconcile_honours_and_updates_probe_memory_backoff() {
    let (_dir, db) = open_db();
    let locked = create_test_product_with_repo(&db, "Locked", Some("git@github.com:locked-org/secret.git"));
    let pr_url = "https://github.com/locked-org/secret/pull/99".to_owned();
    let _chore = chore_in_review_for_product(&db, &locked.id, "Locked PR", &pr_url);

    let stub = StubProbe::new();
    stub.set_err(
        &pr_url,
        &format!("{} SAML enforcement", crate::probe::INACCESSIBLE_PROBE_ERROR_PREFIX),
    );
    let ci_service = CiObservations::default();
    let _interest = ci_service.subscribe(&pr_url);
    let probe = CiObservationProbe::new(stub.clone(), ci_service.clone());
    let publisher = RecordingPublisher::default();
    let state = PassState::default();

    // First adaptive/shared-CI wake hits the permanent SAML error -> records 300s backoff in PassState.
    crate::sweep::reconcile_batch_with_state(
        &db,
        &probe,
        &publisher,
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        Some(&state),
        std::slice::from_ref(&pr_url),
    )
    .await;
    assert_eq!(stub.call_count(&pr_url), 1);

    // 60s later (within the 300s permanent backoff window), a shared-CI wake skips probing PR 99.
    tokio::time::advance(Duration::from_secs(60)).await;
    crate::sweep::reconcile_batch_with_state(
        &db,
        &probe,
        &publisher,
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        Some(&state),
        std::slice::from_ref(&pr_url),
    )
    .await;
    assert_eq!(
        stub.call_count(&pr_url),
        1,
        "PR in permanent backoff must be skipped by shared-CI / adaptive wakes"
    );

    // After the 300s backoff expires, the wake probes again.
    tokio::time::advance(Duration::from_secs(245)).await;
    crate::sweep::reconcile_batch_with_state(
        &db,
        &probe,
        &publisher,
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        Some(&state),
        std::slice::from_ref(&pr_url),
    )
    .await;
    assert_eq!(
        stub.call_count(&pr_url),
        2,
        "PR must be re-probed once permanent backoff expires"
    );
}
