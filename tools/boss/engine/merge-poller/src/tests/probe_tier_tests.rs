//! A detection pass probes the PRs it acts on in full, every pass, and every
//! other tracked PR only for merge or close, on a slower cadence.
//!
//! The pass is driven through `run_one_pass_tracked` against a probe that
//! records which tier asked about which PR. Time is tokio's virtual clock.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;

use super::*;
use crate::pass::PROBE_SNAPSHOT_MAX_AGE;
use crate::probe::FULL_PROBE_CHUNK_SIZE;
use crate::probe_tier::{
    DORMANT_AFTER_SECS, ProbeMemory, SHALLOW_PROBE_INTERVAL, TierInputs, TierReason, compute_merging_urls,
    merging_pr_urls, plan_tiers,
};
use tokio::time::Instant;

/// Full-tier probe that records per-chunk starts and, on the first batch,
/// lets later chunks take longer than [`PROBE_SNAPSHOT_MAX_AGE`]. A second
/// `probe_batch` is the walk's refresh: PR 1 has merged.
struct ChunkingProbe {
    stub: Arc<StubProbe>,
    batches: StdMutex<usize>,
}

impl ChunkingProbe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stub: StubProbe::new(),
            batches: StdMutex::new(0),
        })
    }

    fn batch_count(&self) -> usize {
        *self.batches.lock().unwrap()
    }
}

#[async_trait]
impl MergeProbe for ChunkingProbe {
    async fn probe(&self, url: &str) -> Result<PrLifecycleProbe> {
        self.stub.probe(url).await
    }

    async fn probe_batch(&self, urls: &[String]) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        let batch = {
            let mut batches = self.batches.lock().unwrap();
            *batches += 1;
            *batches
        };
        if batch > 1 {
            self.stub
                .set_with_base_head(&pr(1), PrLifecycleState::Merged, "base", "head");
        }
        let mut out = HashMap::new();
        for (index, chunk) in urls.chunks(FULL_PROBE_CHUNK_SIZE).enumerate() {
            let started = Instant::now();
            let _ = crate::probe_budget::CONTEXT.try_with(|context| {
                context.order.lock().unwrap().observation.record_chunk(chunk, started);
            });
            if index > 0 && batch == 1 {
                tokio::time::advance(PROBE_SNAPSHOT_MAX_AGE + Duration::from_secs(1)).await;
            }
            for url in chunk {
                out.insert(url.clone(), self.stub.probe(url).await.map_err(|err| err.to_string()));
            }
        }
        out
    }
}

/// Like [`ChunkingProbe`], but later chunks of every batch — including a
/// mid-walk refresh — take longer than [`PROBE_SNAPSHOT_MAX_AGE`]. PR 1 stays
/// Open: a stale refresh must not authorize a sweep from that result.
struct AgeingRefreshProbe {
    stub: Arc<StubProbe>,
    batches: StdMutex<usize>,
}

impl AgeingRefreshProbe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stub: StubProbe::new(),
            batches: StdMutex::new(0),
        })
    }

    fn batch_count(&self) -> usize {
        *self.batches.lock().unwrap()
    }
}

#[async_trait]
impl MergeProbe for AgeingRefreshProbe {
    async fn probe(&self, url: &str) -> Result<PrLifecycleProbe> {
        self.stub.probe(url).await
    }

    async fn probe_batch(&self, urls: &[String]) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        *self.batches.lock().unwrap() += 1;
        let mut out = HashMap::new();
        for (index, chunk) in urls.chunks(FULL_PROBE_CHUNK_SIZE).enumerate() {
            let started = Instant::now();
            let _ = crate::probe_budget::CONTEXT.try_with(|context| {
                context.order.lock().unwrap().observation.record_chunk(chunk, started);
            });
            if index > 0 {
                tokio::time::advance(PROBE_SNAPSHOT_MAX_AGE + Duration::from_secs(1)).await;
            }
            for url in chunk {
                out.insert(url.clone(), self.stub.probe(url).await.map_err(|err| err.to_string()));
            }
        }
        out
    }
}

fn pr(n: u64) -> String {
    format!("https://github.com/foo/bar/pull/{n}")
}

fn product(db: &WorkDb, name: &str) -> String {
    create_test_product_with_repo(db, name, Some("git@github.com:foo/bar.git")).id
}

fn row(db: &WorkDb, product_id: &str, n: u64) -> String {
    chore_in_review_for_product(db, product_id, &format!("Card {n}"), &pr(n))
}

async fn pass(db: &WorkDb, probe: &dyn MergeProbe, state: &PassState) -> SweepOutcome {
    run_one_pass_tracked(
        db,
        probe,
        &RecordingPublisher::default(),
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        state,
        Duration::MAX,
    )
    .await
    .0
}

fn is_done(db: &WorkDb, id: &str) -> bool {
    match db.get_work_item(id).unwrap() {
        WorkItem::Chore(task) => task.status == TaskStatus::Done,
        other => panic!("expected chore, got {other:?}"),
    }
}

fn set_of(prs: &[u64]) -> HashSet<String> {
    prs.iter().map(|n| pr(*n)).collect()
}

fn active(ids: &[&str]) -> Option<HashSet<String>> {
    Some(ids.iter().map(|id| (*id).to_owned()).collect())
}

/// An open probe that GitHub last updated at `updated_at`.
fn open_updated_at(url: &str, updated_at: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(url)
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .updated_at(updated_at)
        .build()
}

#[tokio::test(start_paused = true)]
async fn worker_interest_promotes_other_product_and_unbound_prs_to_full_observations() {
    use boss_observation_contracts::ci_observations::{CiObservations, CiReading};
    let (_dir, db) = open_db();
    let other = product(&db, "Other");
    row(&db, &other, 1);
    let service = CiObservations::default();
    let interests: Vec<_> = [pr(1), pr(2)].iter().map(|url| service.subscribe(url)).collect();
    let upstream = TierProbe::new();
    for n in [1, 2] {
        let mut probe = open_updated_at(&pr(n), "2026-11-21T00:00:00Z");
        probe.head_ref_oid = Some("head".to_owned());
        // Use the production parser for the full payload published by the pass.
        probe.ci_checks = crate::probe::parse_probe_json(
            &pr(n),
            &serde_json::json!({
                "state":"OPEN", "headRefOid":"head", "ciRollupComplete":true,
                "statusCheckRollup":[{"name":"ci", "conclusion":"SUCCESS"}],
            })
            .to_string(),
            None,
        )
        .unwrap()
        .ci_checks;
        upstream.stub.set_probe(&pr(n), probe);
    }
    let probe = CiObservationProbe::new(upstream.clone(), service);
    let state = PassState::default();
    state.set_active_products(active(&["another-product"]));
    pass(&db, &probe, &state).await;
    assert_eq!(upstream.take(), (set_of(&[1, 2]), HashSet::new()));
    for interest in interests {
        match interest.current("head") {
            CiReading::Observed(observation) => assert!(observation.result.as_ref().unwrap().settled()),
            other => panic!("full CI observation missing: {other:?}"),
        }
    }
}

#[tokio::test]
async fn worker_interest_is_observed_even_without_any_lifecycle_candidates() {
    use boss_observation_contracts::ci_observations::{CiObservations, CiReading};
    let (_dir, db) = open_db();
    let service = CiObservations::default();
    let interest = service.subscribe(&pr(1));
    let upstream = TierProbe::new();
    upstream.stub.set(&pr(1), PrLifecycleState::Open(OpenPrStatus::clean()));
    let probe = CiObservationProbe::new(upstream.clone(), service);
    pass(&db, &probe, &PassState::default()).await;
    assert_eq!(upstream.take(), (set_of(&[1]), HashSet::new()));
    match interest.current("head") {
        CiReading::Observed(observation) => assert!(observation.result.as_ref().unwrap_err().contains("head SHA")),
        other => panic!("missing-head error was suppressed: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn non_due_interest_does_not_drop_an_active_product_full_probe() {
    use boss_observation_contracts::ci_observations::CiObservations;
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    row(&db, &mono, 1);
    let service = CiObservations::default();
    let _interest = service.subscribe(&pr(1));
    let upstream = TierProbe::new();
    let mut probe_value = PrLifecycleProbe::builder()
        .url(pr(1))
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    probe_value.head_ref_oid = Some("head".to_owned());
    probe_value.ci_checks = crate::probe::parse_probe_json(
        &pr(1),
        &serde_json::json!({
            "state":"OPEN", "headRefOid":"head", "ciRollupComplete":true,
            "statusCheckRollup":[{"name":"ci", "conclusion":"SUCCESS"}],
        })
        .to_string(),
        None,
    )
    .unwrap()
    .ci_checks;
    upstream.stub.set_probe(&pr(1), probe_value);
    let probe = CiObservationProbe::new(upstream.clone(), service);
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));
    pass(&db, &probe, &state).await;
    assert_eq!(upstream.take(), (set_of(&[1]), HashSet::new()));
    tokio::time::advance(Duration::from_secs(1)).await;
    pass(&db, &probe, &state).await;
    assert_eq!(
        upstream.take(),
        (set_of(&[1]), HashSet::new()),
        "an active-product lifecycle candidate is still fully probed while its CI interest is not due"
    );
}

/// A row in the active product gets the full probe on every pass; a row in
/// another product is probed only for merge or close, and only when due.
#[tokio::test(start_paused = true)]
async fn active_product_rows_are_probed_in_full_every_pass() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    row(&db, &mono, 2);
    row(&db, &other, 3);
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    for pass_number in 0..4 {
        pass(&db, probe.as_ref(), &state).await;
        let (full, shallow) = probe.take();
        assert_eq!(
            full,
            set_of(&[1, 2]),
            "pass {pass_number}: the active product is probed in full"
        );
        assert_eq!(
            shallow,
            if pass_number == 0 { set_of(&[3]) } else { HashSet::new() },
            "pass {pass_number}: the other product is probed once, then not until it is due",
        );
        tokio::time::advance(Duration::from_secs(60)).await;
    }
}

/// A merge in a product that is not active is still detected: at once on the
/// first pass, and later on the slow cadence — never faster, and never by a
/// full probe.
#[tokio::test(start_paused = true)]
async fn another_products_merge_is_detected_on_the_shallow_cadence() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    let merged_first = row(&db, &other, 2);
    let merged_later = row(&db, &other, 3);
    let probe = TierProbe::new();
    probe
        .stub
        .set_with_base_head(&pr(2), PrLifecycleState::Merged, "base", "head");
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    let outcome = pass(&db, probe.as_ref(), &state).await;
    assert_eq!(outcome.merged, 1);
    assert!(
        is_done(&db, &merged_first),
        "a merge in another product is seen on the first pass"
    );
    let (full, shallow) = probe.take();
    assert_eq!(full, set_of(&[1]));
    assert!(shallow.contains(&pr(2)) && shallow.contains(&pr(3)));

    probe
        .stub
        .set_with_base_head(&pr(3), PrLifecycleState::Merged, "base", "head");
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert!(
        !is_done(&db, &merged_later),
        "not asked about again until the shallow interval has passed"
    );
    assert_eq!(probe.take().1, HashSet::new());

    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    let outcome = pass(&db, probe.as_ref(), &state).await;
    assert_eq!(outcome.merged, 1);
    assert!(is_done(&db, &merged_later), "seen once the interval has passed");
    let (full, shallow) = probe.take();
    assert_eq!(shallow, set_of(&[3]));
    assert!(!full.contains(&pr(3)), "never by a full probe");
}

/// A parked row is kept only to record that its PR merged or closed, so it is
/// watched on the shallow cadence and still moves to done when the PR merges.
#[tokio::test(start_paused = true)]
async fn a_parked_rows_merge_is_detected_on_the_shallow_cadence() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    row(&db, &mono, 1);
    let parked = row(&db, &mono, 2);
    db.park_work_item_as_actor(&parked, true, Some("not now"), "human")
        .unwrap();
    let probe = TierProbe::new();
    let state = PassState::default();

    pass(&db, probe.as_ref(), &state).await;
    let (full, shallow) = probe.take();
    assert_eq!((full, shallow), (set_of(&[1]), set_of(&[2])));

    probe
        .stub
        .set_with_base_head(&pr(2), PrLifecycleState::Merged, "base", "head");
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert!(!is_done(&db, &parked));

    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    let outcome = pass(&db, probe.as_ref(), &state).await;
    assert_eq!(outcome.merged, 1);
    assert!(
        is_done(&db, &parked),
        "a parked row whose PR merged still moves to done"
    );
}

/// A PR closed without merging is recorded the same way.
#[tokio::test(start_paused = true)]
async fn another_products_unmerged_close_is_detected() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    let closed = row(&db, &other, 2);
    let probe = TierProbe::new();
    probe.stub.set(&pr(2), PrLifecycleState::ClosedUnmerged);
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    let outcome = pass(&db, probe.as_ref(), &state).await;

    assert_eq!(outcome.closed_unmerged, 1);
    assert!(is_done(&db, &closed));
}

/// What a shallow probe finds on an open PR is nothing to act on: the pass
/// walks only the PRs it probed in full.
#[tokio::test(start_paused = true)]
async fn shallow_rows_that_are_still_open_are_not_walked() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    for n in 2..=6 {
        row(&db, &other, n);
    }
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;

    let timings = state.trace().timings();
    let open_walk = timings
        .phases
        .iter()
        .find(|phase| phase.phase == PassPhase::OpenWalk)
        .unwrap();
    assert_eq!(
        (open_walk.items_done, open_walk.items_total),
        (1, 1),
        "{}",
        timings.breakdown()
    );
    assert!(!timings.open_walk_truncated());
}

/// Blocked rows are acted on whatever product they are in.
#[tokio::test(start_paused = true)]
async fn blocked_rows_are_probed_in_full_in_every_product() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    let blocked = row(&db, &other, 2);
    db.mark_chore_blocked_ci_failure(&blocked, &pr(2), None).unwrap();
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;

    let (full, shallow) = probe.take();
    assert_eq!(
        full,
        set_of(&[1, 2]),
        "the blocked row in the other product is probed in full"
    );
    assert_eq!(shallow, HashSet::new());
}

/// A merge in flight is the next thing that happens to a PR, in any product.
#[tokio::test(start_paused = true)]
async fn a_row_with_a_merge_in_flight_is_probed_in_full_in_every_product() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    let merging = row(&db, &other, 2);
    row(&db, &other, 3);
    db.record_merge_intent(&merging, &pr(2), Some("head-2")).unwrap();
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;

    let (full, shallow) = probe.take();
    assert_eq!(full, set_of(&[1, 2]));
    assert_eq!(shallow, set_of(&[3]));
}

/// A PR last seen in a merge queue keeps the full probe after the active
/// products move to another product.
#[tokio::test(start_paused = true)]
async fn a_pr_last_seen_queued_stays_in_the_full_tier() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    row(&db, &other, 2);
    let probe = TierProbe::new();
    probe.stub.states.lock().unwrap().insert(
        pr(2),
        Ok(probe_with_queue_fields(
            true,
            Some("QUEUED"),
            Some(1),
            Some("2026-11-21T00:00:00Z"),
            false,
            None,
        )),
    );
    let state = PassState::default();

    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take().0,
        set_of(&[1, 2]),
        "no product singled out: everything is active"
    );

    state.set_active_products(active(&[&mono]));
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    let (full, shallow) = probe.take();
    assert_eq!((full, shallow), (set_of(&[1, 2]), HashSet::new()));
}

/// Durable queue membership survives an engine restart: a fresh pass with empty
/// in-memory flags still probes a queued other-product row in full.
#[tokio::test(start_paused = true)]
async fn a_queued_other_product_row_is_full_after_restart() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    let queued = row(&db, &other, 2);
    seed_queued(&db, &queued, Some(1), "2026-11-21T00:00:00Z", "QUEUED");
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;

    let (full, shallow) = probe.take();
    assert_eq!(
        (full, shallow),
        (set_of(&[1, 2]), HashSet::new()),
        "durable merge_queue_state puts the other-product row in the full tier"
    );
}

/// A shallow probe that sees GitHub queue the PR promotes it on the next pass.
#[tokio::test(start_paused = true)]
async fn an_external_enqueue_promotes_a_shallow_row_on_the_next_pass() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    row(&db, &other, 2);
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1]), set_of(&[2])));

    probe.stub.states.lock().unwrap().insert(
        pr(2),
        Ok(probe_with_queue_fields(
            true,
            Some("QUEUED"),
            Some(1),
            Some("2026-11-21T00:00:00Z"),
            false,
            None,
        )),
    );
    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    pass(&db, probe.as_ref(), &state).await;
    let (full, shallow) = probe.take();
    assert_eq!(full, set_of(&[1]));
    assert_eq!(
        shallow,
        set_of(&[2]),
        "this pass's shallow probe is what notices the queue"
    );

    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take(),
        (set_of(&[1, 2]), HashSet::new()),
        "queued in memory: full on the next pass"
    );
}

/// A parked row with an active merge request stays in the full tier so the
/// merge is seen on the next pass, not five minutes later. Open-PR upkeep
/// still does not run while it is parked.
#[tokio::test(start_paused = true)]
async fn a_parked_row_with_a_merge_intent_is_probed_in_full() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    row(&db, &mono, 1);
    let parked = row(&db, &mono, 2);
    db.park_work_item_as_actor(&parked, true, Some("not now"), "human")
        .unwrap();
    db.record_merge_intent(&parked, &pr(2), Some("head-2")).unwrap();
    let probe = TierProbe::new();
    let state = PassState::default();

    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take(),
        (set_of(&[1, 2]), HashSet::new()),
        "merge in flight wins over the parked demotion"
    );

    probe
        .stub
        .set_with_base_head(&pr(2), PrLifecycleState::Merged, "base", "head");
    tokio::time::advance(Duration::from_secs(60)).await;
    let outcome = pass(&db, probe.as_ref(), &state).await;
    assert_eq!(outcome.merged, 1);
    assert!(
        is_done(&db, &parked),
        "a parked merge-intent row is marked done on the next full pass"
    );
}

/// The first full chunk answers quickly; later chunks take more than the
/// snapshot's max age. The walk must re-probe before acting, or it would
/// write from an Open result that has since merged.
#[tokio::test(start_paused = true)]
async fn a_slow_later_chunk_ages_the_snapshot_from_the_first_chunk_start() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let first = row(&db, &mono, 1);
    for n in 2..=(FULL_PROBE_CHUNK_SIZE as u64 + 1) {
        row(&db, &mono, n);
    }
    let probe = ChunkingProbe::new();
    let state = PassState::default();

    let outcome = pass(&db, probe.as_ref(), &state).await;

    assert_eq!(
        probe.batch_count(),
        2,
        "the walk re-probes once the first chunk is older than the snapshot max age"
    );
    assert_eq!(outcome.merged, 1);
    assert!(
        is_done(&db, &first),
        "the refresh sees the first PR merge instead of acting on the stale open result"
    );
}

/// The initial snapshot is already stale, so the walk refreshes. That refresh
/// answers Open on the first chunk and then spends more than the snapshot max
/// age on later chunks: the walk must not sweep from that Open result.
#[tokio::test(start_paused = true)]
async fn a_slow_refresh_does_not_authorize_writes_from_an_already_stale_snapshot() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let first = row(&db, &mono, 1);
    for n in 2..=(FULL_PROBE_CHUNK_SIZE as u64 + 1) {
        row(&db, &mono, n);
    }
    let probe = AgeingRefreshProbe::new();
    let state = PassState::default();

    let outcome = pass(&db, probe.as_ref(), &state).await;

    assert_eq!(
        probe.batch_count(),
        1 + usize::from(crate::pass::MAX_PROBE_REFRESHES_PER_PASS),
        "the initial snapshot and every in-budget refresh are each too old to write from"
    );
    assert_eq!(outcome.merged, 0);
    assert!(
        !is_done(&db, &first),
        "the walk must not treat the refresh's early Open result as current"
    );
    let timings = state.trace().timings();
    let open_walk = timings
        .phases
        .iter()
        .find(|phase| phase.phase == PassPhase::OpenWalk)
        .unwrap();
    assert_eq!(
        open_walk.items_done,
        0,
        "no open candidate is swept from a refresh that is already stale: {}",
        timings.breakdown()
    );
    assert!(timings.open_walk_truncated());
}

/// A PR GitHub has not touched for two weeks is watched cheaply, and
/// returns to the full tier as soon as a probe shows it was updated.
#[tokio::test(start_paused = true)]
async fn a_dormant_pr_returns_to_the_full_tier_when_it_is_updated() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    row(&db, &mono, 1);
    row(&db, &mono, 2);
    let probe = TierProbe::new();
    let old = "2020-01-01T00:00:00Z";
    probe
        .stub
        .states
        .lock()
        .unwrap()
        .insert(pr(1), Ok(open_updated_at(&pr(1), old)));
    let state = PassState::default();

    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take().0,
        set_of(&[1, 2]),
        "nothing is known yet, so nothing is dormant"
    );

    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    let (full, shallow) = probe.take();
    assert_eq!(
        (full, shallow),
        (set_of(&[2]), HashSet::new()),
        "dormant, and seen a minute ago"
    );

    // Somebody pushes to PR 1.
    let fresh = chrono::DateTime::from_timestamp(boss_engine_utils::epoch_time::now_epoch_secs(), 0)
        .unwrap()
        .to_rfc3339();
    probe
        .stub
        .states
        .lock()
        .unwrap()
        .insert(pr(1), Ok(open_updated_at(&pr(1), &fresh)));
    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    pass(&db, probe.as_ref(), &state).await;
    let (full, shallow) = probe.take();
    assert_eq!(
        (full, shallow),
        (set_of(&[2]), set_of(&[1])),
        "the shallow probe reads updatedAt"
    );

    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take().0, set_of(&[1, 2]), "active again: full every pass");
}

/// A shallow probe that fails leaves its PR due, so it is asked again next
/// pass rather than waiting out the interval.
#[tokio::test(start_paused = true)]
async fn a_failed_shallow_probe_is_retried_on_the_next_pass() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    row(&db, &other, 2);
    let probe = TierProbe::new();
    probe.stub.set_err(&pr(2), "HTTP 504");
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    for _ in 0..3 {
        pass(&db, probe.as_ref(), &state).await;
        assert_eq!(probe.take().1, set_of(&[2]), "still due after a failure");
        tokio::time::advance(Duration::from_secs(60)).await;
    }
}

/// With no product singled out every product is active, as before tiering.
#[tokio::test(start_paused = true)]
async fn every_product_is_active_when_none_is_singled_out() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    row(&db, &mono, 1);
    row(&db, &other, 2);
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(Some(HashSet::new()));

    pass(&db, probe.as_ref(), &state).await;

    assert_eq!(probe.take(), (set_of(&[1, 2]), HashSet::new()));
}

/// The pass logs, per tier, how many PRs it probed, how many chunks were
/// attempted, failed and deferred, and how long the oldest unobserved PR has
/// gone unseen, so starvation shows as a number that keeps growing.
#[tokio::test(start_paused = true)]
async fn the_pass_logs_probe_tiers_and_the_oldest_unobserved_age() {
    let logs = log_capture::install();
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    for n in 1..=3 {
        row(&db, &mono, 7000 + n);
    }
    for n in 1..=7 {
        row(&db, &other, 8000 + n);
    }
    let probe = TierProbe::new();
    // Never answered: the oldest unobserved age keeps growing.
    for n in 1..=7 {
        probe.stub.set_err(&pr(8000 + n), "HTTP 504");
    }
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;
    tokio::time::advance(Duration::from_secs(400)).await;
    pass(&db, probe.as_ref(), &state).await;

    let logs = String::from_utf8_lossy(&logs.lock()).into_owned();
    let line = logs
        .lines()
        .rev()
        .find(|line| line.contains("probe tiers") && line.contains("shallow_prs=7"))
        .unwrap_or_else(|| panic!("no tier line in:\n{logs}"));
    for expected in [
        "full_prs=3",
        "full_observed=3",
        "shallow_prs=7",
        "shallow_due=7",
        "shallow_observed=0",
        "shallow_oldest_unobserved_secs=400",
        "full_oldest_unobserved_secs=0",
        "rows_active_product=3",
        "rows_other_product=7",
    ] {
        assert!(line.contains(expected), "{expected} missing from: {line}");
    }
}

// ── The tier decision, without a pass ──────────────────────────────────────

fn candidate(work_item_id: &str, product_id: &str, n: u64) -> PendingMergeCheck {
    PendingMergeCheck {
        work_item_id: work_item_id.to_owned(),
        product_id: product_id.to_owned(),
        pr_url: pr(n),
    }
}

#[test]
fn the_tier_decision_orders_merging_before_parked_before_product_before_dormancy() {
    let now = Instant::now();
    let rows = [
        candidate("parked-merging", "a", 1),
        candidate("merging-elsewhere", "b", 2),
        candidate("elsewhere", "b", 3),
        candidate("dormant", "a", 4),
        candidate("live", "a", 5),
    ];
    let mut memory = ProbeMemory::default();
    memory.track(&rows.iter().map(|row| row.pr_url.as_str()).collect(), now);
    let epoch_now = 1_800_000_000;
    memory.observe_full(&pr(4), &open_updated_at(&pr(4), "2020-01-01T00:00:00Z"), now);
    let parked: HashSet<String> = ["parked-merging".to_owned()].into();
    let merging: HashSet<String> = ["parked-merging".to_owned(), "merging-elsewhere".to_owned()].into();
    let active_products: HashSet<String> = ["a".to_owned()].into();

    let plan = plan_tiers(
        &TierInputs::builder()
            .always_full(vec![])
            .in_review(&rows)
            .parked(&parked)
            .merge_in_flight(&merging)
            .active_products(&active_products)
            .build(),
        &memory,
        now,
        epoch_now,
    );

    assert_eq!(plan.full, vec![pr(1), pr(2), pr(5)]);
    assert_eq!(plan.shallow, vec![pr(3), pr(4)]);
    let counts = |reason: TierReason| plan.reasons.get(reason.key()).copied().unwrap_or(0);
    assert_eq!(counts(TierReason::Parked), 0);
    assert_eq!(counts(TierReason::MergeInFlight), 2);
    assert_eq!(counts(TierReason::OtherProduct), 1);
    assert_eq!(counts(TierReason::Dormant), 1);
    assert_eq!(counts(TierReason::ActiveProduct), 1);
}

/// A PR watched only for merge or close is shallow on its own account, and
/// rides the full probe when another row needs one for the same PR.
#[test]
fn a_terminal_watch_pr_is_shallow_unless_another_row_needs_it_in_full() {
    let now = Instant::now();
    let rows = [candidate("live", "a", 1)];
    let watched = [pr(1), pr(2), pr(2)];
    let no_ids: HashSet<String> = HashSet::new();
    let mut memory = ProbeMemory::default();
    memory.track(&[pr(1).as_str(), pr(2).as_str()].into_iter().collect(), now);

    let plan = plan_tiers(
        &TierInputs::builder()
            .always_full(vec![])
            .in_review(&rows)
            .parked(&no_ids)
            .merge_in_flight(&no_ids)
            .terminal_watch(watched.iter().map(String::as_str).collect())
            .build(),
        &memory,
        now,
        1_800_000_000,
    );

    assert_eq!((plan.full, plan.shallow), (vec![pr(1)], vec![pr(2)]));
    assert_eq!(plan.shallow_due, vec![pr(2)], "never observed is due at once");
    assert_eq!(plan.reasons.get(TierReason::TerminalWatch.key()).copied(), Some(3));
}

#[test]
fn unknown_merges_in_flight_probe_every_row_in_full() {
    let now = Instant::now();
    let rows = [candidate("elsewhere", "b", 1), candidate("parked", "b", 2)];
    let mut memory = ProbeMemory::default();
    memory.track(&rows.iter().map(|row| row.pr_url.as_str()).collect(), now);
    let parked: HashSet<String> = ["parked".to_owned()].into();
    let active_products: HashSet<String> = ["a".to_owned()].into();

    let plan = plan_tiers(
        &TierInputs::builder()
            .always_full(vec![])
            .in_review(&rows)
            .parked(&parked)
            .active_products(&active_products)
            .build(),
        &memory,
        now,
        1_800_000_000,
    );

    assert_eq!((plan.full, plan.shallow), (vec![pr(1), pr(2)], vec![]));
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

#[test]
fn error_backoff_flag_off_makes_observe_error_and_backoff_noops() {
    let _restore = RestoreErrorBackoff::off();
    let now = Instant::now();
    let url = pr(1);
    let mut memory = ProbeMemory::default();
    memory.track(&[url.as_str()].into_iter().collect(), now);
    memory.observe_error(
        &url,
        &format!("{} SAML enforcement", crate::probe::INACCESSIBLE_PROBE_ERROR_PREFIX),
        ProbeDepth::Full,
        false,
        false,
        now,
    );
    assert!(
        !memory.is_backed_off_for(&url, false, now + Duration::from_secs(1)),
        "flag off: observe_error must not arm backoff"
    );
    memory.record_dequeue_checked(&url, Some("head"), Some("2026-12-13T20:00:00Z"), now);
    assert!(
        memory.should_check_dequeue(
            &url,
            Some("head"),
            Some("2026-12-13T20:00:00Z"),
            now + Duration::from_secs(1)
        ),
        "flag off: idle dequeue throttle must not apply"
    );
}

#[test]
fn merging_urls_include_blocked_rows_and_treat_unread_merge_state_as_all_merging() {
    let now = Instant::now();
    let blocked = candidate("blocked-merging", "a", 1);
    let idle = candidate("idle-review", "a", 2);
    let mut memory = ProbeMemory::default();
    memory.track(
        &[blocked.pr_url.as_str(), idle.pr_url.as_str()].into_iter().collect(),
        now,
    );
    let merging_ids: HashSet<String> = ["blocked-merging".to_owned()].into();
    let no_ids: HashSet<String> = HashSet::new();

    let inputs = TierInputs::builder()
        .always_full(vec![blocked.pr_url.as_str()])
        .in_review(std::slice::from_ref(&idle))
        .parked(&no_ids)
        .merge_in_flight(&merging_ids)
        .extra_merge_candidates(vec![&blocked])
        .build();
    let merging = compute_merging_urls(&inputs, &memory);
    assert!(
        merging.contains(blocked.pr_url.as_str()),
        "a blocked row with a pending merge must count as merging"
    );
    assert!(
        !merging.contains(idle.pr_url.as_str()),
        "an idle in_review row without a merge must not count as merging"
    );

    let all = merging_pr_urls([&blocked, &idle], None, Some(&memory));
    assert_eq!(
        all.len(),
        2,
        "an unreadable merge-in-flight set must treat every candidate as merging"
    );
}

#[test]
fn a_merged_row_whose_retirement_was_not_confirmed_stays_on_the_full_tier() {
    let now = Instant::now();
    let row = candidate("merged-failed-retire", "a", 1);
    let mut memory = ProbeMemory::default();
    memory.track(&[row.pr_url.as_str()].into_iter().collect(), now);
    let probe = PrLifecycleProbe::builder()
        .url(pr(1))
        .state(PrLifecycleState::Merged)
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    memory.observe_full(&pr(1), &probe, now);
    assert!(
        !memory.is_non_retiring(&pr(1)),
        "a merged observation without a refused base must not mark the row non-retiring"
    );

    let no_ids: HashSet<String> = HashSet::new();
    let plan = plan_tiers(
        &TierInputs::builder()
            .always_full(vec![])
            .in_review(std::slice::from_ref(&row))
            .parked(&no_ids)
            .merge_in_flight(&no_ids)
            .build(),
        &memory,
        now,
        1_800_000_000,
    );
    assert_eq!(
        plan.full,
        vec![pr(1)],
        "failed retirement must stay on the full tier for the next pass"
    );
    assert!(plan.shallow.is_empty());

    memory.mark_non_retiring(&pr(1));
    let demoted = plan_tiers(
        &TierInputs::builder()
            .always_full(vec![])
            .in_review(std::slice::from_ref(&row))
            .parked(&no_ids)
            .merge_in_flight(&no_ids)
            .build(),
        &memory,
        now,
        1_800_000_000,
    );
    assert_eq!(demoted.shallow, vec![pr(1)]);
    assert!(demoted.full.is_empty());
}

#[test]
fn error_backoff_flag_off_does_not_demote_intentionally_non_retiring_rows() {
    let _restore = RestoreErrorBackoff::off();
    let now = Instant::now();
    let row = candidate("refused-base", "a", 1);
    let mut memory = ProbeMemory::default();
    memory.track(&[row.pr_url.as_str()].into_iter().collect(), now);
    let probe = PrLifecycleProbe::builder()
        .url(pr(1))
        .state(PrLifecycleState::Merged)
        .base_branch_error("PR targets `feature-base` instead of default branch `main`")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    memory.observe_full(&pr(1), &probe, now);
    memory.mark_non_retiring(&pr(1));
    let no_ids: HashSet<String> = HashSet::new();
    let plan = plan_tiers(
        &TierInputs::builder()
            .always_full(vec![])
            .in_review(std::slice::from_ref(&row))
            .parked(&no_ids)
            .merge_in_flight(&no_ids)
            .build(),
        &memory,
        now,
        1_800_000_000,
    );
    assert_eq!(plan.full, vec![pr(1)], "flag off: terminal demotion must not apply");
}

#[test]
fn memory_forgets_untracked_prs_and_never_remembers_an_unmerged_verdict() {
    let now = Instant::now();
    let mut memory = ProbeMemory::default();
    memory.track(&[pr(1).as_str(), pr(2).as_str()].into_iter().collect(), now);
    memory.observe_shallow(&pr(1), Some("2020-01-01T00:00:00Z"), true, now);
    assert!(memory.is_queued(&pr(1)), "a shallow probe can notice a queue");
    memory.observe_shallow(&pr(1), Some("2020-01-01T00:00:00Z"), false, now);
    assert!(!memory.is_queued(&pr(1)));
    assert!(memory.is_dormant(&pr(1), 1_800_000_000));
    assert!(!memory.is_dormant(&pr(2), 1_800_000_000), "never probed is not dormant");
    assert!(!memory.shallow_due(&pr(1), now));
    assert!(memory.shallow_due(&pr(2), now), "never observed is always due");

    memory.track(&[pr(2).as_str()].into_iter().collect(), now);
    assert!(
        !memory.is_dormant(&pr(1), 1_800_000_000),
        "forgotten with the row; a returning PR starts unobserved",
    );
    assert_eq!(DORMANT_AFTER_SECS, 14 * 24 * 60 * 60);
}

#[tokio::test(start_paused = true)]
async fn per_url_error_backoff_preserves_single_blip_grace_and_backs_off_inaccessible_prs() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let _healthy = row(&db, &mono, 1);
    let _transient = row(&db, &mono, 2);
    let _inaccessible = row(&db, &mono, 3);
    let merging = row(&db, &mono, 4);
    db.record_merge_intent(&merging, &pr(4), Some("head-4")).unwrap();

    let probe = TierProbe::new();
    probe.stub.set_err(&pr(2), "HTTP 502 Bad Gateway");
    probe.stub.set_err(
        &pr(3),
        &format!(
            "{} Resource protected by organization SAML enforcement",
            crate::probe::INACCESSIBLE_PROBE_ERROR_PREFIX
        ),
    );
    probe.stub.set_err(&pr(4), "HTTP 502 Bad Gateway");
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // Pass 1 (t = 0s): all 4 PRs probed in Full.
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 3, 4]), HashSet::new()));

    // Pass 2 (t = 60s):
    // - PR 2 had 1 transient failure -> 0 added backoff (retried immediately so single blips add 0 latency);
    // - PR 3 had an inaccessible failure -> immediately backed off for 300s (skipped at t=60..240);
    // - PR 4 has an active merge request -> never backed off on transient failures.
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 4]), HashSet::new()));

    // Pass 3 (t = 120s): PR 2 hit its 2nd consecutive transient failure at t=60 -> backed off 120s until t=180s.
    // PR 4 (merge in flight) still probed without backoff!
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 4]), HashSet::new()));

    // Pass 4 (t = 180s): PR 2's 120s transient backoff expires -> retried; PR 3 still backed off until t=300s.
    probe.stub.set(&pr(2), PrLifecycleState::Open(OpenPrStatus::clean()));
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 4]), HashSet::new()));

    // Pass 5 (t = 300s): PR 3's 300s permanent backoff expires -> rechecked once, fails again -> backs off 600s.
    tokio::time::advance(Duration::from_secs(120)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 3, 4]), HashSet::new()));

    tokio::time::advance(Duration::from_secs(300)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take(),
        (set_of(&[1, 2, 4]), HashSet::new()),
        "2nd inaccessible failure backs off 600s, so t=600s is still withheld"
    );
}

#[tokio::test(start_paused = true)]
async fn request_level_auth_or_query_rejection_does_not_back_off_prs_and_recovery_probes_all() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let _first = row(&db, &mono, 1);
    let _second = row(&db, &mono, 2);
    let _third = row(&db, &mono, 3);
    let merging = row(&db, &mono, 4);
    db.record_merge_intent(&merging, &pr(4), Some("head-4")).unwrap();

    let probe = TierProbe::new();
    let auth_error = format!(
        "{} HTTP 401: Bad credentials",
        crate::probe::PASS_LEVEL_PROBE_ERROR_PREFIX
    );
    for n in 1..=3 {
        probe.stub.set_err(&pr(n), &auth_error);
    }
    probe.stub.set_err(&pr(4), crate::query_rejection::QUERY_REJECTED);
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // One pass sees an auth outage on most PRs and a request-level query
    // rejection on the merging PR. Neither is evidence about those PRs.
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 3, 4]), HashSet::new()));
    {
        let tiering = state.tiering();
        for n in 1..=4 {
            assert!(
                !tiering.memory.is_backed_off_for(&pr(n), n == 4, Instant::now()),
                "pass-level failure must not back off PR {n}"
            );
        }
    }

    // GitHub recovers: the next pass must probe every PR, including the one
    // with a merge in flight.
    for n in 1..=4 {
        probe.stub.set(&pr(n), PrLifecycleState::Open(OpenPrStatus::clean()));
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 3, 4]), HashSet::new()));
}

#[tokio::test]
async fn fallback_budget_deferral_records_no_backoff() {
    let url = pr(1);
    let probe = CommandMergeProbe::new();
    let results = probe
        .probe_batch_with_deadline(std::slice::from_ref(&url), Instant::now(), ProbeDepth::Full)
        .await;
    let err = results[&url].as_ref().unwrap_err();
    assert!(
        crate::probe_budget::is_deadline_error(err),
        "the fallback-budget branch must use the deadline error marker, got {err}"
    );

    let now = Instant::now();
    let mut memory = ProbeMemory::default();
    let live: HashSet<&str> = [url.as_str()].into_iter().collect();
    memory.track(&live, now);
    memory.observe_error(&url, err, ProbeDepth::Full, false, false, now);
    for elapsed_secs in [1, 60, 600] {
        assert!(
            !memory.is_backed_off_for(&url, false, now + Duration::from_secs(elapsed_secs)),
            "a fallback-budget deferral must not back off the unqueried PR"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn non_retiring_terminal_prs_demote_to_shallow_cadence_until_reopened() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let _open = row(&db, &mono, 1);
    // PR 2 merges into a non-default base branch, so `refuse_unlanded_base`
    // deliberately keeps the row in `in_review` instead of retiring it to `done`.
    let _refused_merge = row(&db, &mono, 2);
    // PR 3 is a `human_driven` card whose PR closed unmerged; `mark_chore_pr_closed_unmerged`
    // leaves `human_driven` rows in `in_review` by design.
    let human_closed = row(&db, &mono, 3);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET human_driven = 1 WHERE id = ?1", [&human_closed])
        .unwrap();

    let probe = TierProbe::new();
    let mut non_default_merged = PrLifecycleProbe::builder()
        .url(pr(2))
        .state(PrLifecycleState::Merged)
        .base_ref_name("feature-base")
        .base_branch_error("PR targets `feature-base` instead of default branch `main`")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build();
    non_default_merged.updated_at = Some("2026-12-13T18:00:00Z".to_owned());
    probe.stub.set_probe(&pr(2), non_default_merged);
    probe.stub.set(&pr(3), PrLifecycleState::ClosedUnmerged);

    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // Pass 1 (t = 0s): all 3 probed in Full; PR 2 & PR 3 stay `in_review`.
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 2, 3]), HashSet::new()));
    assert!(!is_done(&db, &human_closed));

    // Passes at t = 60s, 120s, 180s, 240s: neither PR 2 nor PR 3 burns Full probes!
    for _ in 0..4 {
        tokio::time::advance(Duration::from_secs(60)).await;
        pass(&db, probe.as_ref(), &state).await;
        assert_eq!(probe.take(), (set_of(&[1]), HashSet::new()));
    }

    // At t = 300s (`SHALLOW_PROBE_INTERVAL`): closed-unmerged PR 3 gets a cheap
    // shallow recheck (and if reopened on GitHub, returns to Full next pass);
    // already-merged PR 2 stays quiet until its 1-hour recheck window.
    probe.stub.set(&pr(3), PrLifecycleState::Open(OpenPrStatus::clean()));
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1]), set_of(&[3])));

    // Next pass (t = 360s): reopened PR 3 is back in Full!
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (set_of(&[1, 3]), HashSet::new()));
}

/// A closed-unmerged PR with a non-default base is retired by the normal
/// close path (`refuse_unlanded_base` is deliberately skipped for closes).
/// If that retirement fails, the failure must not be mistaken for intentional
/// base-refusal retention: the row stays on the full tier and is retried.
#[tokio::test(start_paused = true)]
async fn failed_closed_retirement_on_non_default_base_stays_on_full_tier() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let closed = row(&db, &mono, 1);
    db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_closed_unmerged_retire
             BEFORE UPDATE OF status ON tasks
             WHEN NEW.status = 'done'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated closed-unmerged retirement failure');
             END;",
        )
        .unwrap();

    let probe = TierProbe::new();
    probe.stub.set_probe(
        &pr(1),
        PrLifecycleProbe::builder()
            .url(pr(1))
            .state(PrLifecycleState::ClosedUnmerged)
            .base_ref_name("feature-base")
            .base_branch_error("PR targets `feature-base` instead of default branch `main`")
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build(),
    );
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    let outcome = pass(&db, probe.as_ref(), &state).await;
    assert_eq!(outcome.closed_unmerged, 0, "the simulated retirement must fail");
    assert!(!is_done(&db, &closed));
    assert!(
        !state.tiering().memory.is_non_retiring(&pr(1)),
        "a failed close retirement is not intentional base-refusal retention"
    );
    assert_eq!(probe.take(), (set_of(&[1]), HashSet::new()));

    // The next full pass must retry the failed close retirement rather than
    // leaving the row on the five-minute shallow cadence.
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take(),
        (set_of(&[1]), HashSet::new()),
        "the closed row must be full-probed again after the failed retirement"
    );
    assert!(!is_done(&db, &closed));
}

/// Transient backoff earned while a PR is idle must be bypassed and cleared as
/// soon as a merge is requested or the PR is remembered as queued.
#[tokio::test(start_paused = true)]
async fn transient_backoff_earned_while_idle_is_cleared_when_merge_requested() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let _healthy = row(&db, &mono, 1);
    let merging_later = row(&db, &mono, 2);

    let probe = TierProbe::new();
    probe.stub.set_err(&pr(2), "HTTP 502 Bad Gateway");
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // Pass 1 (grace) & Pass 2 (arms 120s transient backoff) while PR 2 is idle.
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take().0, set_of(&[1, 2]));
    tokio::time::advance(Duration::from_secs(30)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take().0, set_of(&[1, 2]));

    // Confirm PR 2 is currently backed off while still idle.
    tokio::time::advance(Duration::from_secs(10)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take().0,
        set_of(&[1]),
        "idle PR 2 should be withheld during transient backoff"
    );

    // Now a merge is requested for PR 2 while its transient backoff is still active.
    db.record_merge_intent(&merging_later, &pr(2), Some("head-2")).unwrap();
    probe
        .stub
        .set_with_base_head(&pr(2), PrLifecycleState::Merged, "base", "head-2");

    tokio::time::advance(Duration::from_secs(10)).await;
    let outcome = pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take().0,
        set_of(&[1, 2]),
        "active merge must bypass and clear idle transient backoff immediately"
    );
    assert_eq!(outcome.merged, 1);
    assert!(is_done(&db, &merging_later));
}

/// A `blocked_conflict` row with a merge in flight must not earn transient
/// backoff: `compute_merging_urls` has to include blocked lists, not only
/// `in_review`.
#[tokio::test(start_paused = true)]
async fn blocked_conflict_row_with_pending_merge_is_not_backed_off_on_transient_errors() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let blocked = row(&db, &mono, 1);
    db.mark_chore_blocked_merge_conflict(&blocked, &pr(1)).unwrap();
    db.record_merge_intent(&blocked, &pr(1), Some("head-1")).unwrap();

    let probe = TierProbe::new();
    probe.stub.set_err(&pr(1), "HTTP 502 Bad Gateway");
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take().0, set_of(&[1]));
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take().0,
        set_of(&[1]),
        "the second consecutive transient error is still a grace for merging rows"
    );
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(
        probe.take().0,
        set_of(&[1]),
        "a blocked row with a merge in flight must keep the full probe after repeated transient errors"
    );
}

/// A PR remembered as queued (even without a local merge_intent row) must be
/// treated as merging by both `plan_tiers` and `probe_by_tier` so transient
/// errors never back it off.
#[tokio::test(start_paused = true)]
async fn queued_pr_without_merge_intent_never_accumulates_transient_backoff() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let _queued = row(&db, &mono, 1);

    let probe = TierProbe::new();
    let mut queued_probe = PrLifecycleProbe::builder()
        .url(pr(1))
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .in_merge_queue(true)
        .labels(Vec::new())
        .review(PrReviewState::Approved { reviewers: Vec::new() })
        .build();
    queued_probe.updated_at = Some("2026-12-13T18:00:00Z".to_owned());
    probe.stub.set_probe(&pr(1), queued_probe);

    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // Pass 1 observes PR 1 in the merge queue -> `memory.is_queued` is true.
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take().0, set_of(&[1]));

    // Subsequent transient failures must not back off the queued PR.
    probe.stub.set_err(&pr(1), "HTTP 503 Service Unavailable");
    for _ in 0..4 {
        tokio::time::advance(Duration::from_secs(30)).await;
        pass(&db, probe.as_ref(), &state).await;
        assert_eq!(
            probe.take().0,
            set_of(&[1]),
            "queued PR must stay in Full on every pass without transient backoff"
        );
    }
}

/// A backed-off stranded-blocked PR is skipped by the stranded-blocked walk
/// instead of being walked with no probe result.
#[tokio::test(start_paused = true)]
async fn backed_off_stranded_blocked_pr_is_skipped_by_stranded_walk() {
    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let stranded = row(&db, &mono, 1);
    {
        let conn = db.connect().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = NULL WHERE id = ?1",
            [&stranded],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions
                 (id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch, status,
                  revision_task_id, created_at)
             VALUES ('cr-stranded-backoff', ?1, ?2, ?3, 1, 'branch-1', 'main', 'pending', ?2, '0')",
            rusqlite::params![&mono, &stranded, &pr(1)],
        )
        .unwrap();
    }
    assert_eq!(db.list_chores_stranded_blocked_remediation().unwrap().len(), 1);

    let probe = TierProbe::new();
    probe.stub.set_err(
        &pr(1),
        &format!("{} SAML enforcement", crate::probe::INACCESSIBLE_PROBE_ERROR_PREFIX),
    );
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // Pass 1 probes PR 1, hits permanent error, arms 300s backoff.
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take().0, set_of(&[1]));

    // Pass 2 (t = 60s): PR 1 is backed off -> not probed AND skipped by StrandedBlocked walk.
    tokio::time::advance(Duration::from_secs(60)).await;
    pass(&db, probe.as_ref(), &state).await;
    assert_eq!(probe.take(), (HashSet::new(), HashSet::new()));
    let timings = state.trace().timings();
    let stranded_phase = timings
        .phases
        .iter()
        .find(|phase| phase.phase == PassPhase::StrandedBlocked)
        .unwrap();
    assert_eq!(
        stranded_phase.items_done, 0,
        "backed-off stranded-blocked PR must be filtered out of StrandedBlocked walk"
    );
}

/// A backed-off `blocked_ci` PR must not receive dequeue timeline queries on
/// `merge_poller.merge_queue` while its lifecycle probe is backed off, unless
/// it has an active merge in flight.
#[tokio::test(start_paused = true)]
async fn backed_off_blocked_ci_pr_skips_dequeue_query_unless_merging() {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::{Arc, Mutex};

    let (_dir, db) = open_db();
    let mono = product(&db, "Mono");
    let idle_blocked = row(&db, &mono, 1);
    let merging_blocked = row(&db, &mono, 2);
    db.mark_chore_blocked_ci_failure(&idle_blocked, &pr(1), None).unwrap();
    db.mark_chore_blocked_ci_failure(&merging_blocked, &pr(2), None)
        .unwrap();
    db.record_merge_intent(&merging_blocked, &pr(2), Some("head-2"))
        .unwrap();

    let probe = TierProbe::new();
    let saml_err = format!("{} SAML enforcement", crate::probe::INACCESSIBLE_PROBE_ERROR_PREFIX);
    probe.stub.set_err(&pr(1), &saml_err);
    probe.stub.set_err(&pr(2), &saml_err);
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    let dequeue_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let queries_ref = dequeue_queries.clone();
    let dequeue_runner: crate::probe::TestProbeRunner = Arc::new(move |args| {
        let query = args
            .iter()
            .find_map(|a| a.strip_prefix("query="))
            .unwrap_or("")
            .to_owned();
        queries_ref.lock().unwrap().push(query);
        Box::pin(async move {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: serde_json::json!({ "data": {} }).to_string().into_bytes(),
                stderr: Vec::new(),
            })
        })
    });

    crate::merge_queue::TEST_DEQUEUE_RUNNER
        .scope(dequeue_runner, async {
            // Pass 1 (t = 0s): both fail with permanent SAML error -> 300s backoff armed.
            // Neither is queried for dequeue events on pass 1 because probe_results has Err.
            pass(&db, probe.as_ref(), &state).await;
            assert_eq!(probe.take().0, set_of(&[1, 2]));
            assert!(
                dequeue_queries.lock().unwrap().is_empty(),
                "pass 1 failed probes should not trigger dequeue queries"
            );

            // Pass 2 (t = 60s): both are backed off (absent from probe_results).
            // Idle blocked_ci PR 1 must be skipped; actively merging PR 2 is kept.
            tokio::time::advance(Duration::from_secs(60)).await;
            pass(&db, probe.as_ref(), &state).await;
            assert_eq!(probe.take(), (HashSet::new(), HashSet::new()));

            let queries = dequeue_queries.lock().unwrap();
            assert_eq!(
                queries.len(),
                1,
                "only the actively merging blocked_ci PR should trigger a dequeue query"
            );
            assert!(
                queries[0].contains("number: 2"),
                "expected dequeue query for merging PR 2, got: {}",
                queries[0]
            );
            assert!(
                !queries[0].contains("number: 1"),
                "backed-off idle blocked_ci PR 1 must not be queried for dequeue events, got: {}",
                queries[0]
            );
        })
        .await;
}

fn draft_audit_rows(db: &WorkDb, work_item_id: &str) -> Vec<(String, String)> {
    let conn = db.connect().unwrap();
    let mut statement = conn
        .prepare(
            "SELECT property, basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property LIKE 'pr_draft_%' ORDER BY id",
        )
        .unwrap();
    statement
        .query_map([work_item_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn open_probe(url: String, is_draft: bool) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(url)
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .is_draft(is_draft)
        .build()
}

struct DraftFlagPublisher(bool);

#[async_trait]
impl ExecutionPublisher for DraftFlagPublisher {
    async fn publish(&self, _: &str, _: &str, _: &str, _: &str) {}
    async fn publish_work_item_changed(&self, _: &str, _: &str, _: &str) {}
    async fn publish_frontend_event_on_product(&self, _: &str, _: boss_protocol::FrontendEvent) {}

    fn feature_flag_enabled(&self, flag: &str) -> bool {
        if flag == boss_feature_flags::PR_DRAFT_STATE_OBSERVATION_FLAG {
            self.0
        } else {
            false
        }
    }
}

async fn pass_with_draft_flag(db: &WorkDb, probe: &dyn MergeProbe, state: &PassState, enabled: bool) {
    run_one_pass_tracked(
        db,
        probe,
        &DraftFlagPublisher(enabled),
        SweepHandlers {
            cube_client: None,
            completion_handler: None,
            host: None,
            parked_ids: None,
        },
        state,
        Duration::MAX,
    )
    .await;
}

/// A shallow-tier open PR whose draft state flips on GitHub has its publish
/// and return-to-draft transitions recorded in the ledger without ever being
/// promoted to a full probe.
#[tokio::test(start_paused = true)]
async fn shallow_tier_draft_state_changes_are_recorded_across_passes() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    let task = row(&db, &other, 2);
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    // Pass 1: baseline as draft (shallow tier).
    probe.stub.set_probe(&pr(2), open_probe(pr(2), true));
    pass_with_draft_flag(&db, probe.as_ref(), &state, true).await;
    assert_eq!(probe.take(), (HashSet::new(), set_of(&[2])));
    assert!(draft_audit_rows(&db, &task).is_empty());

    // Pass 2: flipped to ready on GitHub (shallow tier).
    probe.stub.set_probe(&pr(2), open_probe(pr(2), false));
    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    pass_with_draft_flag(&db, probe.as_ref(), &state, true).await;
    assert_eq!(probe.take(), (HashSet::new(), set_of(&[2])));

    // Pass 3: returned to draft on GitHub (shallow tier).
    probe.stub.set_probe(&pr(2), open_probe(pr(2), true));
    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    pass_with_draft_flag(&db, probe.as_ref(), &state, true).await;
    assert_eq!(probe.take(), (HashSet::new(), set_of(&[2])));

    assert_eq!(
        draft_audit_rows(&db, &task),
        vec![
            (
                boss_work_db::DRAFT_PUBLISHED_PROPERTY.to_owned(),
                boss_work_db::OBSERVED_BASIS.to_owned()
            ),
            (
                boss_work_db::DRAFT_RETURNED_PROPERTY.to_owned(),
                boss_work_db::OBSERVED_BASIS.to_owned()
            ),
        ]
    );
}

/// With `pr_draft_state_observation` off, shallow-tier draft-state changes are
/// not recorded.
#[tokio::test(start_paused = true)]
async fn shallow_tier_draft_state_changes_are_skipped_when_flag_is_disabled() {
    let (_dir, db) = open_db();
    let (mono, other) = (product(&db, "Mono"), product(&db, "Other"));
    let task = row(&db, &other, 2);
    let probe = TierProbe::new();
    let state = PassState::default();
    state.set_active_products(active(&[&mono]));

    probe.stub.set_probe(&pr(2), open_probe(pr(2), true));
    pass_with_draft_flag(&db, probe.as_ref(), &state, false).await;

    probe.stub.set_probe(&pr(2), open_probe(pr(2), false));
    tokio::time::advance(SHALLOW_PROBE_INTERVAL).await;
    pass_with_draft_flag(&db, probe.as_ref(), &state, false).await;

    assert!(draft_audit_rows(&db, &task).is_empty());
}
