//! Clock-independent work-count and equivalence tests for fleet snapshot
//! mapping and prepared shadow routing.
//!
//! Prepared decisions must not rebuild history-derived state (finished-run
//! indices, quota-sample grouping, burn intervals) or trigger shadow routing on
//! unchanged claim/refresh/release retries. Burn estimation still reads the
//! prebuilt burn intervals linearly per decision.
//!
//! For the full 30-day history wall-clock 20 ms budgets, run the manual
//! optimized target:
//! `bazel test --compilation_mode=opt //tools/boss/engine/router-fleet:perf_opt_test`

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use boss_engine_router_fleet::{PolicyShadowRouter, with_work_counts};
use boss_work_db::{
    DispatchClaimOutcome, HistoryLoadCounts, PreparedShadowFleet, RouterFleetInputs, ShadowRoute, ShadowRouteRequest,
    ShadowRouter, WorkDb, history_load_counts, reset_history_load_counts,
};
use perf_fixtures::{current_epoch_secs, populate_db, realistic_inputs, sample_request, seed_claimable_execution};

#[derive(Default)]
struct RouterCallCounts {
    route_calls: AtomicUsize,
    prepare_fleet_calls: AtomicUsize,
    prepared_route_calls: AtomicUsize,
}

impl RouterCallCounts {
    fn reset(&self) {
        self.route_calls.store(0, Ordering::SeqCst);
        self.prepare_fleet_calls.store(0, Ordering::SeqCst);
        self.prepared_route_calls.store(0, Ordering::SeqCst);
    }

    fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.route_calls.load(Ordering::SeqCst),
            self.prepare_fleet_calls.load(Ordering::SeqCst),
            self.prepared_route_calls.load(Ordering::SeqCst),
        )
    }
}

struct CountingShadowRouter {
    inner: PolicyShadowRouter,
    counts: Arc<RouterCallCounts>,
}

impl ShadowRouter for CountingShadowRouter {
    fn route(&self, fleet: &RouterFleetInputs, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute> {
        self.counts.route_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.route(fleet, request, now_epoch_s)
    }

    fn prepare_fleet(&self, fleet: &RouterFleetInputs) -> Option<Box<dyn PreparedShadowFleet>> {
        self.counts.prepare_fleet_calls.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.prepare_fleet(fleet)?;
        Some(Box::new(CountingPreparedFleet {
            inner,
            counts: Arc::clone(&self.counts),
        }))
    }
}

struct CountingPreparedFleet {
    inner: Box<dyn PreparedShadowFleet>,
    counts: Arc<RouterCallCounts>,
}

impl PreparedShadowFleet for CountingPreparedFleet {
    fn route(&self, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute> {
        self.counts.prepared_route_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.route(request, now_epoch_s)
    }
}

/// An unchanged claim/refresh/release retry must neither trigger shadow routing
/// nor read quota or finished-run history, including on the calling thread's
/// shadow-input signature path. The fixture is anchored to the current time so
/// the stored history is visible to the 30-day load window on both the calling
/// thread and the shadow worker.
fn assert_unchanged_retries_touch_no_history(inputs: &RouterFleetInputs, now: i64) {
    let db = WorkDb::open_in_memory().unwrap();
    populate_db(&db, inputs);
    seed_claimable_execution(&db);
    let call_counts = Arc::new(RouterCallCounts::default());
    db.install_shadow_router(Arc::new(CountingShadowRouter {
        inner: PolicyShadowRouter::default(),
        counts: Arc::clone(&call_counts),
    }))
    .unwrap();

    let cycle = || {
        assert_eq!(
            db.claim_execution_for_dispatch("exec_claim").unwrap(),
            DispatchClaimOutcome::Won
        );
        let _ = db.refresh_execution_driver_decision("exec_claim");
        assert!(db.release_dispatch_claim("exec_claim").unwrap());
    };
    cycle();
    db.flush_route_shadow();
    let warm = call_counts.snapshot();
    assert!(
        warm.1 > 0,
        "warm-up must prepare or route the seeded history (route={}, prepare_fleet={}, prepared_route={})",
        warm.0,
        warm.1,
        warm.2,
    );
    call_counts.reset();
    reset_history_load_counts();

    let iterations = 10_u32;
    for _ in 0..iterations {
        cycle();
    }
    db.flush_route_shadow();

    let (route_calls, prepare_fleet_calls, prepared_route_calls) = call_counts.snapshot();
    assert_eq!(
        (route_calls, prepare_fleet_calls, prepared_route_calls),
        (0, 0, 0),
        "unchanged claim/refresh/release retries must not trigger shadow routing work \
         (route={route_calls}, prepare_fleet={prepare_fleet_calls}, prepared_route={prepared_route_calls})"
    );
    let load_counts = history_load_counts();
    assert_eq!(
        load_counts,
        HistoryLoadCounts::default(),
        "unchanged claim/refresh/release retries must not load quota or finished-run history \
         from the database (at {now}: {load_counts:?})"
    );
}

#[test]
fn prepared_decision_reuses_history_derived_state() {
    // Anchor timestamps to the wall clock so the stored samples and finished
    // runs fall inside the 30-day window read by the shadow worker and by the
    // calling thread's shadow-input signature after claim/refresh/release.
    let now = current_epoch_secs();
    // Route after the newest sample so the worker-seconds lookups run instead
    // of returning early on an empty interval.
    let route_now = now + 600;
    // Two histories differing by 3x in both quota samples and finished runs,
    // with the same live runs.
    let small_inputs = realistic_inputs(now, 100, 1, 3_600);
    let large_inputs = realistic_inputs(now, 300, 3, 3_600);
    assert!(
        large_inputs.quota_samples.len() >= small_inputs.quota_samples.len() * 2,
        "large history must have substantially more quota samples ({} vs {})",
        large_inputs.quota_samples.len(),
        small_inputs.quota_samples.len(),
    );
    assert_eq!(large_inputs.finished.len(), small_inputs.finished.len() * 3);

    let router = PolicyShadowRouter::default();
    let req = sample_request("exec_live_0");

    let small_direct = router.route(&small_inputs, &req, route_now).unwrap();
    let (small_prepared, small_prepare_counts) = with_work_counts(|| {
        router
            .prepare_fleet(&small_inputs)
            .expect("PolicyShadowRouter prepares small fleet")
    });
    assert!(
        small_prepare_counts.finished_index.rows_indexed > 0,
        "prepare must index finished runs (got {})",
        small_prepare_counts.finished_index.rows_indexed
    );
    assert!(
        small_prepare_counts.quota_samples.grouped > 0,
        "prepare must group quota samples (got {})",
        small_prepare_counts.quota_samples.grouped
    );
    let (small_route, small_counts) = with_work_counts(|| small_prepared.route(&req, route_now).unwrap());
    assert_eq!(small_route.chosen_driver, small_direct.chosen_driver);
    assert_eq!(small_route.wait_reason, small_direct.wait_reason);

    let large_direct = router.route(&large_inputs, &req, route_now).unwrap();
    let large_prepared = router
        .prepare_fleet(&large_inputs)
        .expect("PolicyShadowRouter prepares large fleet");
    let (large_route, large_counts) = with_work_counts(|| large_prepared.route(&req, route_now).unwrap());
    assert_eq!(large_route.chosen_driver, large_direct.chosen_driver);
    assert_eq!(large_route.wait_reason, large_direct.wait_reason);

    eprintln!(
        "small ({} samples, {} finished): {small_counts:?}",
        small_inputs.quota_samples.len(),
        small_inputs.finished.len()
    );
    eprintln!(
        "large ({} samples, {} finished): {large_counts:?}",
        large_inputs.quota_samples.len(),
        large_inputs.finished.len()
    );

    assert_eq!(
        small_counts.burn_intervals_built, 0,
        "prepared decision must not rebuild burn intervals"
    );
    assert_eq!(
        large_counts.burn_intervals_built, 0,
        "prepared decision must not rebuild burn intervals"
    );
    assert_eq!(
        small_counts.finished_index.rows_indexed, 0,
        "prepared decision must not rebuild finished-run indices"
    );
    assert_eq!(
        large_counts.finished_index.rows_indexed, 0,
        "prepared decision must not rebuild finished-run indices"
    );
    assert_eq!(
        small_counts.quota_samples.grouped, 0,
        "prepared decision must not regroup quota samples"
    );
    assert_eq!(
        large_counts.quota_samples.grouped, 0,
        "prepared decision must not regroup quota samples"
    );
    assert_eq!(
        large_counts.quota_samples.visited, small_counts.quota_samples.visited,
        "quota samples visited must not grow with history"
    );
    assert!(
        large_counts.quota_samples.visited < small_inputs.quota_samples.len(),
        "prepared decision must not scan all quota samples ({} visited vs {} total)",
        large_counts.quota_samples.visited,
        small_inputs.quota_samples.len()
    );
    assert_eq!(
        large_counts.finished_index.lookups, small_counts.finished_index.lookups,
        "finished-run index lookups must not grow with history"
    );
    assert!(
        small_counts.finished_index.lookups > 0 && large_counts.finished_index.lookups > 0,
        "worker-seconds must query the finished-run index (small={}, large={})",
        small_counts.finished_index.lookups,
        large_counts.finished_index.lookups,
    );
    assert!(
        small_counts.finished_index.entries_examined > 0 && large_counts.finished_index.entries_examined > 0,
        "worker-seconds must examine finished-run index entries (small={}, large={})",
        small_counts.finished_index.entries_examined,
        large_counts.finished_index.entries_examined,
    );
    assert!(
        large_counts.finished_index.entries_examined <= small_counts.finished_index.entries_examined.saturating_mul(2),
        "finished-run index entries examined must grow sub-linearly with a 3x history \
         (small={}, large={})",
        small_counts.finished_index.entries_examined,
        large_counts.finished_index.entries_examined,
    );
    assert_eq!(
        large_counts.live_runs_visited, small_counts.live_runs_visited,
        "live runs visited must not grow with history"
    );
    assert!(
        small_counts.live_runs_visited > 0 && large_counts.live_runs_visited > 0,
        "worker-seconds must visit live runs (small={}, large={})",
        small_counts.live_runs_visited,
        large_counts.live_runs_visited,
    );
    assert_eq!(
        large_counts.burn_intervals_patched, small_counts.burn_intervals_patched,
        "burn intervals patched must not grow with history"
    );

    // Populate an in-memory WorkDb with the larger history and verify the cold
    // load returns every row and matches the direct route.
    let db = WorkDb::open_in_memory().unwrap();
    populate_db(&db, &large_inputs);
    let snapshot = boss_engine_router_fleet::load_fleet_snapshot(&db, now).unwrap();
    let valid_burn_intervals = snapshot
        .burn_intervals
        .iter()
        .filter(|i| !i.crossed_reset && !i.crossed_billing_period && i.end_used_bps >= i.start_used_bps)
        .count();
    assert!(
        valid_burn_intervals > 100,
        "expected realistic cycles to produce many valid burn intervals, got {valid_burn_intervals}"
    );

    let cold_inputs = db.load_router_fleet_inputs(now).unwrap();
    assert_eq!(
        cold_inputs.quota_samples.len(),
        large_inputs.quota_samples.len(),
        "cold DB load must return all quota samples"
    );
    assert_eq!(
        cold_inputs.finished.len(),
        large_inputs.finished.len(),
        "cold DB load must return all finished runs"
    );
    assert_eq!(
        cold_inputs.live.len(),
        large_inputs.live.len(),
        "cold DB load must return all live runs"
    );
    let cold_prepared = router
        .prepare_fleet(&cold_inputs)
        .expect("PolicyShadowRouter prepares cold fleet");
    let (cold_route, cold_counts) = with_work_counts(|| cold_prepared.route(&req, route_now).unwrap());
    let mut cold_excluding = cold_inputs;
    cold_excluding.live.retain(|row| row.execution_id != req.execution_id);
    let cold_direct_route = router.route(&cold_excluding, &req, route_now).unwrap();
    assert_eq!(cold_route.chosen_driver, cold_direct_route.chosen_driver);
    assert_eq!(cold_route.wait_reason, cold_direct_route.wait_reason);
    assert_eq!(cold_counts.burn_intervals_built, 0);
    assert_eq!(cold_counts.finished_index.rows_indexed, 0);
    assert_eq!(cold_counts.quota_samples.grouped, 0);

    // Verify unchanged claim/refresh/release retries against both history sizes
    // with timestamps visible to the real wall clock read by the shadow worker.
    assert_unchanged_retries_touch_no_history(&small_inputs, now);
    assert_unchanged_retries_touch_no_history(&large_inputs, now);
}
