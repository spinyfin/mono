//! Manual optimized-only 30-day performance budget test.
//!
//! Not part of PR, main, or merge-queue builds. Run explicitly with:
//! `bazel test --compilation_mode=opt //tools/boss/engine/router-fleet:perf_opt_test`

#[cfg(debug_assertions)]
#[test]
fn requires_optimized_build() {
    panic!(
        "perf_opt_test must be run in an optimized build: \
         bazel test --compilation_mode=opt //tools/boss/engine/router-fleet:perf_opt_test"
    );
}

#[cfg(not(debug_assertions))]
mod opt_only {
    use std::sync::Arc;
    use std::time::Instant;

    use boss_engine_router_fleet::PolicyShadowRouter;
    use boss_work_db::{DispatchClaimOutcome, ShadowRouter, WorkDb};
    use perf_fixtures::{current_epoch_secs, populate_db, realistic_inputs, sample_request, seed_claimable_execution};

    #[test]
    fn realistic_30_day_history_meets_20ms_budgets() {
        let test_start = Instant::now();
        let now = current_epoch_secs();
        // 30 days of 15-minute quota samples across all 8 drivers (~23k entries, ~46k windows)
        // and 30,000 finished runs + 16 live runs, with realistic weekly and 5-hour reset cycles.
        let t = Instant::now();
        let inputs = realistic_inputs(now, 30_000, 30, 900);
        let fixture_generation_ms = t.elapsed().as_secs_f64() * 1_000.0;
        eprintln!(
            "bench inputs: {} quota_samples, {} finished runs, {} live runs",
            inputs.quota_samples.len(),
            inputs.finished.len(),
            inputs.live.len(),
        );
        eprintln!("timing: fixture_generation={fixture_generation_ms:.1} ms");

        let t = Instant::now();
        let db = WorkDb::open_in_memory().unwrap();
        let db_open_ms = t.elapsed().as_secs_f64() * 1_000.0;
        let t = Instant::now();
        populate_db(&db, &inputs);
        let populate_db_ms = t.elapsed().as_secs_f64() * 1_000.0;
        let t = Instant::now();
        let snapshot = boss_engine_router_fleet::load_fleet_snapshot(&db, now).unwrap();
        let load_fleet_snapshot_ms = t.elapsed().as_secs_f64() * 1_000.0;
        let valid_burn_intervals = snapshot
            .burn_intervals
            .iter()
            .filter(|i| !i.crossed_reset && !i.crossed_billing_period && i.end_used_bps >= i.start_used_bps)
            .count();
        let total_burn_intervals = snapshot.burn_intervals.len();
        eprintln!(
            "timing: db_open={db_open_ms:.1} ms populate_db={populate_db_ms:.1} ms \
             load_fleet_snapshot={load_fleet_snapshot_ms:.1} ms"
        );
        eprintln!("burn intervals: {valid_burn_intervals} valid / {total_burn_intervals} total");
        assert!(
            valid_burn_intervals > 1_000,
            "expected realistic cycles to produce many valid burn intervals, got {valid_burn_intervals}"
        );

        let router = PolicyShadowRouter::default();
        let req = sample_request("exec_live_0");
        let t_single = Instant::now();
        let single_route = router.route(&inputs, &req, now).unwrap();
        let single_ms = t_single.elapsed().as_secs_f64() * 1_000.0;

        let t_prepare = Instant::now();
        let prepared = router
            .prepare_fleet(&inputs)
            .expect("PolicyShadowRouter prepares fleet");
        let prepare_ms = t_prepare.elapsed().as_secs_f64() * 1_000.0;

        let iterations = 20_u32;
        let t_decisions = Instant::now();
        let mut last_route = None;
        for i in 0..iterations {
            let exec_id = format!("exec_live_{}", i % 14);
            let r = sample_request(&exec_id);
            last_route = Some(prepared.route(&r, now + i64::from(i / 5)).unwrap());
        }
        let avg_decision_ms = t_decisions.elapsed().as_secs_f64() * 1_000.0 / f64::from(iterations);
        let first_prepared = prepared.route(&req, now).unwrap();
        assert_eq!(first_prepared.chosen_driver, single_route.chosen_driver);
        assert_eq!(first_prepared.wait_reason, single_route.wait_reason);
        assert!(last_route.is_some());

        let t_cold_load = Instant::now();
        let cold_inputs = db.load_router_fleet_inputs(now).unwrap();
        let cold_load_ms = t_cold_load.elapsed().as_secs_f64() * 1_000.0;
        let t_cold_prepare = Instant::now();
        let cold_prepared = router
            .prepare_fleet(&cold_inputs)
            .expect("PolicyShadowRouter prepares cold fleet");
        let cold_prepare_ms = t_cold_prepare.elapsed().as_secs_f64() * 1_000.0;
        let t_cold_route = Instant::now();
        let cold_route = cold_prepared.route(&req, now).unwrap();
        let cold_route_ms = t_cold_route.elapsed().as_secs_f64() * 1_000.0;
        let cold_total_ms = cold_load_ms + cold_prepare_ms + cold_route_ms;
        let cold_compute_ms = cold_prepare_ms + cold_route_ms;
        let t_cold_clone = Instant::now();
        let mut cold_excluding = cold_inputs.clone();
        cold_excluding.live.retain(|row| row.execution_id != req.execution_id);
        let cold_clone_ms = t_cold_clone.elapsed().as_secs_f64() * 1_000.0;
        let t_cold_direct = Instant::now();
        let cold_direct_route = router.route(&cold_excluding, &req, now).unwrap();
        let cold_direct_ms = t_cold_direct.elapsed().as_secs_f64() * 1_000.0;
        eprintln!(
            "indexed single route(): {single_ms:.2} ms | prepare_fleet(): {prepare_ms:.2} ms | avg prepared.route() ({iterations} calls): {avg_decision_ms:.2} ms"
        );
        eprintln!("cold comparison: clone={cold_clone_ms:.2} ms direct route={cold_direct_ms:.2} ms");
        eprintln!(
            "cold DB decision: load={cold_load_ms:.2} ms + prepare={cold_prepare_ms:.2} ms + route={cold_route_ms:.2} ms = total {cold_total_ms:.2} ms (compute={cold_compute_ms:.2} ms; loaded {} quota_samples, {} finished runs, {} live runs)",
            cold_inputs.quota_samples.len(),
            cold_inputs.finished.len(),
            cold_inputs.live.len(),
        );
        assert_eq!(cold_inputs.quota_samples.len(), inputs.quota_samples.len());
        assert_eq!(cold_inputs.finished.len(), inputs.finished.len());
        assert_eq!(cold_inputs.live.len(), inputs.live.len());
        assert_eq!(cold_route.chosen_driver, cold_direct_route.chosen_driver);
        assert_eq!(cold_route.wait_reason, cold_direct_route.wait_reason);

        assert!(
            avg_decision_ms < 20.0,
            "average prepared shadow decision took {avg_decision_ms:.2} ms, exceeding 20 ms budget"
        );
        assert!(
            cold_compute_ms < 20.0,
            "cold shadow prepare+route took {cold_compute_ms:.2} ms (prepare={cold_prepare_ms:.2}, route={cold_route_ms:.2}), exceeding 20 ms budget"
        );

        seed_claimable_execution(&db);
        db.install_shadow_router(Arc::new(PolicyShadowRouter::default()))
            .unwrap();

        let wall_now = current_epoch_secs();
        let visible = db.load_router_fleet_inputs(wall_now).unwrap();
        assert_eq!(
            visible.quota_samples.len(),
            inputs.quota_samples.len(),
            "wall-clock load at {wall_now} must return all seeded quota samples so claim/refresh/release retries see the 30-day history"
        );
        assert_eq!(
            visible.finished.len(),
            inputs.finished.len(),
            "wall-clock load at {wall_now} must return all seeded finished runs so claim/refresh/release retries see the 30-day history"
        );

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

        let retry_iterations = 10_u32;
        let t_retries = Instant::now();
        for _ in 0..retry_iterations {
            cycle();
        }
        let avg_retry_ms = t_retries.elapsed().as_secs_f64() * 1_000.0 / f64::from(retry_iterations);
        eprintln!("unchanged claim/refresh/release ({retry_iterations} retries): {avg_retry_ms:.2} ms/retry");
        assert!(
            avg_retry_ms < 20.0,
            "unchanged claim/refresh/release took {avg_retry_ms:.2} ms per retry, exceeding 20 ms signature budget"
        );

        let t_teardown = Instant::now();
        drop(db);
        drop(snapshot);
        drop(inputs);
        drop(prepared);
        drop(cold_prepared);
        drop(cold_excluding);
        let teardown_ms = t_teardown.elapsed().as_secs_f64() * 1_000.0;
        let total_ms = test_start.elapsed().as_secs_f64() * 1_000.0;
        let setup_ms = fixture_generation_ms + db_open_ms + populate_db_ms + load_fleet_snapshot_ms;
        eprintln!("timing: setup_total={setup_ms:.1} ms teardown={teardown_ms:.1} ms total={total_ms:.1} ms");
    }
}
