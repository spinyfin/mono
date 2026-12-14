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

/// Worst-case CI detection when the full sweep is not contributing (a
/// shallow-tier PR, for example in a non-active product, or with a
/// throttled sweep): `CiObservations` has already doubled to
/// [`MAX_CI_INTERVAL`], then CI completes. The next poll must observe
/// settlement within that bound.
#[tokio::test(start_paused = true)]
async fn shallow_tier_ci_settles_within_max_interval_after_backoff_has_grown() {
    let (_dir, db) = open_db();
    let archive = create_test_product_with_repo(&db, "Archive", Some("git@github.com:foo/archive.git"));
    let url = "https://github.com/foo/archive/pull/7";
    let _row = chore_in_review_for_product(&db, &archive.id, "Shallow CI", url);

    let upstream = TierProbe::new();
    upstream.stub.set_probe(url, observed_at(url, "head", ""));
    let state = PassState::default();
    state.set_active_products(Some(std::collections::HashSet::from([
        "a-different-active-product".to_owned()
    ])));
    let publisher = RecordingPublisher::default();

    // No CI subscriber yet: this proves the row really is planned shallow
    // because its product is outside the active set.
    run_one_pass_tracked(
        &db,
        upstream.as_ref(),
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
    let (full, shallow) = upstream.take();
    assert!(full.is_empty(), "a non-active product must not be full-probed");
    assert_eq!(shallow, std::collections::HashSet::from([url.to_owned()]));

    let service = CiObservations::default();
    let interest = service.subscribe(url);
    let probe = CiObservationProbe::new(upstream.clone(), service.clone());

    // The subscription wakes through the same keyed reconcile path the
    // poller's CiObservations timer drives. Its unchanged in-flight result
    // doubles the interval until it reaches the 240s ceiling.
    for expected_interval in [30, 60, 120, 240] {
        let due_at = service.next_due().expect("a live CI interest has a timer");
        tokio::time::advance(due_at.saturating_duration_since(tokio::time::Instant::now())).await;
        let due = service.due_urls();
        assert_eq!(due, vec![url.to_owned()], "the timer must wake this PR");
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
        )
        .await;
        assert_eq!(
            service.next_due().unwrap() - tokio::time::Instant::now(),
            Duration::from_secs(expected_interval),
            "unchanged CI must back off to the next interval"
        );
        let (full, _) = upstream.take();
        assert_eq!(
            full,
            std::collections::HashSet::from([url.to_owned()]),
            "the timer wake must observe the shallow-tier PR"
        );
    }
    assert!(
        !read(&interest, "head").result.as_ref().unwrap().settled(),
        "the fixture must reach MAX_CI_INTERVAL while CI is still running"
    );

    // CI completes immediately after the poll that reached the ceiling.
    upstream.stub.set_probe(url, observed_at(url, "head", "SUCCESS"));
    let completed_at = tokio::time::Instant::now();

    // An ordinary full sweep before the CI timer expires must not full-probe
    // the row: it is still shallow, and neither timer is due.
    tokio::time::advance(Duration::from_secs(30)).await;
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
        Duration::MAX,
    )
    .await;
    let (full, shallow) = upstream.take();
    assert!(
        full.is_empty(),
        "an intermediate pass must not full-probe the shallow row"
    );
    assert!(shallow.is_empty(), "neither the shallow nor CI timer is due yet");

    // The poller's own CiObservations timer is what performs the next wake.
    let due_at = service.next_due().expect("the CI interest remains subscribed");
    tokio::time::advance(due_at.saturating_duration_since(tokio::time::Instant::now())).await;
    let due = service.due_urls();
    assert_eq!(due, vec![url.to_owned()], "the MAX-interval timer must wake the PR");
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
    )
    .await;

    assert!(read(&interest, "head").result.as_ref().unwrap().settled());
    let latency = tokio::time::Instant::now() - completed_at;
    assert!(
        latency <= MAX_CI_INTERVAL,
        "worst-case shared-CI detection on a shallow-tier PR must stay within MAX_CI_INTERVAL, got {latency:?}"
    );
    assert_eq!(latency, MAX_CI_INTERVAL, "the fixture must reach the full bound");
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

struct RestoreErrorBackoff(bool);

impl RestoreErrorBackoff {
    fn off() -> Self {
        let previous = crate::error_backoff_enabled();
        crate::set_error_backoff_enabled(false);
        Self(previous)
    }
}

impl Drop for RestoreErrorBackoff {
    fn drop(&mut self) {
        crate::set_error_backoff_enabled(self.0);
    }
}

#[tokio::test]
async fn stranded_blocked_terminal_rows_stay_listed_when_error_backoff_is_off() {
    let _restore = RestoreErrorBackoff::off();

    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "Stranded terminal off", Some("git@github.com:foo/bar.git"));
    let merged_url = "https://github.com/foo/bar/pull/911";
    let merged_chore = chore_in_review_for_product(&db, &product.id, "Merged stranded off", merged_url);
    db.update_work_item(
        &merged_chore,
        crate::work::WorkItemPatch {
            status: Some("blocked".into()),
            blocked_reason: Some(String::new()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions
                 (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch, status,
                  revision_task_id, created_at)
             VALUES ('cr-term-flag-off', ?1, ?2, ?3, 911, 'feature', 'main', 'pending', ?2, '0')",
            rusqlite::params![&product.id, &merged_chore, merged_url],
        )
        .unwrap();
    }

    let probe = StubProbe::new();
    probe.set_with_base_head(merged_url, PrLifecycleState::Merged, "base-1", "head-1");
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
    assert_eq!(outcome.merged, 0, "flag off: stranded-blocked terminal must not retire");
    match db.get_work_item(&merged_chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, TaskStatus::Blocked),
        other => panic!("expected chore, got {other:?}"),
    }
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

#[test]
fn unread_merge_state_does_not_demote_subscribed_ci_prs() {
    let service = CiObservations::default();
    let url = "https://github.com/foo/bar/pull/301";
    let _sub = service.subscribe(url);
    let probe = CiObservationProbe::new(StubProbe::new(), service);
    let results = HashMap::from([(
        url.to_owned(),
        Ok(PrLifecycleProbe::builder()
            .url(url)
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::InFlight,
            }))
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build()),
    )]);
    let observations = crate::pass::poll_observations_with_ci(&[url.to_owned()], &results, &probe, None);
    let mut schedule = crate::schedule::PrPollSchedule::default();
    let now = Instant::now();
    schedule.apply_sweep_observations(&observations, now, Duration::from_secs(60));
    let due = schedule.drain_due_within(now + Duration::from_secs(45), Duration::ZERO);
    assert!(
        due.contains(&url.to_owned()),
        "unreadable merge-in-flight must treat every PR as merging and keep the Hot slot"
    );
}

#[test]
fn error_backoff_flag_off_keeps_subscribed_ci_prs_on_hot() {
    let _restore = RestoreErrorBackoff::off();
    let service = CiObservations::default();
    let url = "https://github.com/foo/bar/pull/302";
    let _sub = service.subscribe(url);
    let probe = CiObservationProbe::new(StubProbe::new(), service);
    let results = HashMap::from([(
        url.to_owned(),
        Ok(PrLifecycleProbe::builder()
            .url(url)
            .state(PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::InFlight,
            }))
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build()),
    )]);
    let none: std::collections::HashSet<String> = std::collections::HashSet::new();
    let observations = crate::pass::poll_observations_with_ci(&[url.to_owned()], &results, &probe, Some(&none));
    let mut schedule = crate::schedule::PrPollSchedule::default();
    let now = Instant::now();
    schedule.apply_sweep_observations(&observations, now, Duration::from_secs(60));
    let due = schedule.drain_due_within(now + Duration::from_secs(45), Duration::ZERO);
    assert!(
        due.contains(&url.to_owned()),
        "flag off: CI-only Hot-to-Cold demotion must not apply"
    );
}

#[tokio::test(start_paused = true)]
async fn representative_85_pr_hour_load_records_cost_and_detection_latency() {
    use std::os::unix::process::ExitStatusExt;

    #[derive(Default, Clone, Debug)]
    struct BucketStats {
        calls: u64,
        units: u64,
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

    // Reports the current implementation's call volume, GraphQL cost and
    // detection latency on this fixture; it is not a comparison against
    // another implementation.
    let stats = after_stats.lock().unwrap().clone();
    let sweep = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_SWEEP, "graphql"))
        .cloned()
        .unwrap_or_default();
    let sweep_cli = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_SWEEP, "cli"))
        .cloned()
        .unwrap_or_default();
    let adaptive = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_ADAPTIVE, "graphql"))
        .cloned()
        .unwrap_or_default();
    let adaptive_cli = stats
        .get(&(boss_gh_telemetry::callers::MERGE_POLLER_ADAPTIVE, "cli"))
        .cloned()
        .unwrap_or_default();
    let mq = stats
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

    let total_units = sweep.units + adaptive.units + mq.units;
    eprintln!(
        "\n=== 85-PR Representative 1-Hour Load ===\n\
         - merge_poller.sweep (graphql): calls={}, units/hr={}, errors={} ({:.2}%)\n\
         - merge_poller.sweep (cli):     calls={}, units/hr=0, errors={} ({:.2}%)\n\
         - merge_poller.adaptive (gql):  calls={}, units/hr={}, errors={} ({:.2}%)\n\
         - merge_poller.adaptive (cli):  calls={}, units/hr=0, errors={} ({:.2}%)\n\
         - merge_poller.merge_queue:     calls={}, units/hr={}, errors={} ({:.2}%)\n\
         - TOTAL GraphQL units/hr: {}\n\
         - Detection latency: merge={}s (queued Hot PR 54), shared-CI={}s (subscribed PR 42)\n",
        sweep.calls,
        sweep.units,
        sweep.errors,
        pct(sweep.errors, sweep.calls),
        sweep_cli.calls,
        sweep_cli.errors,
        pct(sweep_cli.errors, sweep_cli.calls),
        adaptive.calls,
        adaptive.units,
        adaptive.errors,
        pct(adaptive.errors, adaptive.calls),
        adaptive_cli.calls,
        adaptive_cli.errors,
        pct(adaptive_cli.errors, adaptive_cli.calls),
        mq.calls,
        mq.units,
        mq.errors,
        pct(mq.errors, mq.calls),
        total_units,
        merge_latency.as_secs(),
        ci_latency.as_secs(),
    );

    assert_eq!(
        sweep_cli.calls, 0,
        "zero CLI fallbacks on partial or healthy GraphQL batches"
    );
    assert_eq!(adaptive_cli.calls, 0, "zero adaptive CLI fallbacks");
    assert_eq!(adaptive.errors, 0, "zero adaptive GraphQL errors");
    // PR 57 (`NOT_FOUND`) retires on pass 1 (1 partial-batch error); PR 60 (`FORBIDDEN`) backs off
    // exponentially 5m -> 10m -> 20m -> 40m -> 60m (~4-5 batch checks across 1h).
    assert!(
        sweep.errors <= 12,
        "expected <= 12 backed-off partial-batch errors across 1h, got {}",
        sweep.errors
    );
    assert!(
        merge_latency <= Duration::from_secs(40),
        "queued merge detection should stay within the 40s Hot-tier bound, got {merge_latency:?}"
    );
    assert!(
        ci_latency <= MAX_CI_INTERVAL,
        "subscribed CI detection should stay within the 240s CiObservations bound, got {ci_latency:?}"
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

/// A live worker CI interest caps transient backoff at the same 240s
/// ceiling `CiObservations` uses for an unchanged, unsettled CI result. The
/// ordinary 15-minute transient maximum would leave the waiting worker
/// unpublished long after GitHub recovered.
async fn reconcile_ci_cap_probe(
    db: &WorkDb,
    probe: &CiObservationProbe,
    publisher: &RecordingPublisher,
    state: &PassState,
    pr_url: &str,
) {
    let urls = [pr_url.to_owned()];
    crate::sweep::reconcile_batch_with_state(
        db,
        probe,
        publisher,
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        Some(state),
        &urls,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn shared_ci_interest_caps_transient_backoff_at_max_ci_interval() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "Mono", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/77".to_owned();
    let _chore = chore_in_review_for_product(&db, &product.id, "CI-watched PR", &pr_url);

    let stub = StubProbe::new();
    stub.set_err(&pr_url, "HTTP 502 Bad Gateway");
    let ci_service = CiObservations::default();
    let _interest = ci_service.subscribe(&pr_url);
    let probe = CiObservationProbe::new(stub.clone(), ci_service);
    let publisher = RecordingPublisher::default();
    let state = PassState::default();

    // Full-tier grace, then 120s, then 240s. The fourth failure would earn
    // 480s without the CI-interest cap; it must be held to MAX_CI_INTERVAL.
    reconcile_ci_cap_probe(&db, &probe, &publisher, &state, &pr_url).await;
    assert_eq!(stub.call_count(&pr_url), 1);
    tokio::time::advance(Duration::from_secs(60)).await;
    reconcile_ci_cap_probe(&db, &probe, &publisher, &state, &pr_url).await;
    assert_eq!(stub.call_count(&pr_url), 2);
    tokio::time::advance(Duration::from_secs(120)).await;
    reconcile_ci_cap_probe(&db, &probe, &publisher, &state, &pr_url).await;
    assert_eq!(stub.call_count(&pr_url), 3);
    tokio::time::advance(Duration::from_secs(240)).await;
    reconcile_ci_cap_probe(&db, &probe, &publisher, &state, &pr_url).await;
    assert_eq!(stub.call_count(&pr_url), 4);

    tokio::time::advance(MAX_CI_INTERVAL - Duration::from_secs(1)).await;
    reconcile_ci_cap_probe(&db, &probe, &publisher, &state, &pr_url).await;
    assert_eq!(
        stub.call_count(&pr_url),
        4,
        "the CI-interest backoff must still be active one second before the cap"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    reconcile_ci_cap_probe(&db, &probe, &publisher, &state, &pr_url).await;
    assert_eq!(
        stub.call_count(&pr_url),
        5,
        "a CI-subscribed PR must be probed again at the 240s cap, not the 480s transient delay"
    );
}

#[tokio::test(start_paused = true)]
async fn queued_subscription_only_pr_does_not_earn_transient_backoff() {
    let (_dir, db) = open_db();
    let url = "https://github.com/foo/bar/pull/812";

    // A successful full observation establishes the PR as queued in
    // `ProbeMemory`. There is deliberately no lifecycle candidate row, so
    // only the CI subscription puts this URL in `probe_urls`.
    let service = CiObservations::default();
    let _interest = service.subscribe(url);
    let upstream = TierProbe::new();
    let mut queued = observed_at(url, "head", "");
    queued.in_merge_queue = true;
    upstream.stub.set_probe(url, queued);
    let probe = CiObservationProbe::new(upstream.clone(), service.clone());
    let publisher = RecordingPublisher::default();
    let state = PassState::default();
    let due = service.due_urls();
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
    )
    .await;
    assert_eq!(upstream.stub.call_count(url), 1);
    assert!(state.tiering().memory.is_queued(url));

    // The same transient error repeats. Without treating this queued URL as
    // merging, the second error arms 120s of backoff and the third timer wake
    // is skipped. The CI subscription's own 30s -> 60s -> 120s cadence must
    // drive all three probes.
    upstream.stub.set_err(url, "HTTP 502 Bad Gateway");
    for expected_calls in 2..=4 {
        let due_at = service.next_due().expect("the CI subscription stays live");
        tokio::time::advance(due_at.saturating_duration_since(tokio::time::Instant::now())).await;
        let due = service.due_urls();
        assert_eq!(due, vec![url.to_owned()]);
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
        )
        .await;
        assert_eq!(
            upstream.stub.call_count(url),
            expected_calls,
            "a queued subscription-only PR must not be suppressed by transient backoff"
        );
        assert!(state.tiering().memory.is_queued(url));
    }
}
