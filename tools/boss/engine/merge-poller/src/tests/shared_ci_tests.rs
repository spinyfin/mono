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
    assert!(
        service.claim(PR).unwrap().publish(&Ok(observed("head", "SUCCESS"))),
        "a GitHub-lagging head is still published; lifecycle writes keep it"
    );
    assert_eq!(third.current("new"), CiReading::Pending);
    assert!(read(&third, "head").result.as_ref().unwrap().settled());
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

#[tokio::test(start_paused = true)]
async fn stale_announced_head_backs_off_keeps_lifecycle_and_unblocks_waiters() {
    const LIVE: &str = "https://github.com/foo/bar/pull/19";
    let service = CiObservations::default();
    let interest = service.subscribe(LIVE);
    service.announce_head(LIVE, "stale");
    let upstream = StubProbe::new();
    upstream.set_probe(LIVE, observed_at(LIVE, "live", ""));
    let probe = CiObservationProbe::new(upstream.clone(), service.clone());
    for interval in [30, 60, 120, 240, 240] {
        let results = probe_full_batch(&probe, &[LIVE.to_owned()]).await;
        assert!(
            results.contains_key(LIVE),
            "head mismatch must not drop the lifecycle observation"
        );
        assert!(results[LIVE].is_ok());
        let wait = service.next_due().unwrap() - tokio::time::Instant::now();
        assert_eq!(wait, Duration::from_secs(interval));
        tokio::time::advance(wait).await;
    }
    assert_eq!(interest.current("stale"), CiReading::Stale);
    assert!(!read(&interest, "live").result.as_ref().unwrap().settled());
    assert_eq!(upstream.call_count(LIVE), 5);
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
