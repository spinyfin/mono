//! Regression coverage for snapshot-to-router admission and observational reads.
use super::*;
use boss_engine_router::*;

fn candidate(fleet: &FleetSnapshot, driver: &str) -> Candidate {
    // Isolate this driver's capacity from policy fallback to other drivers.
    let mut fleet = fleet.clone();
    for (slug, state) in &mut fleet.drivers {
        state.enabled = slug == driver;
    }
    candidate_among_enabled(&fleet, driver)
}

fn covered(fleet: &FleetSnapshot, driver: &str) -> bool {
    fleet.drivers[driver]
        .credit_coverage
        .as_ref()
        .is_some_and(DriverCreditCoverage::covers_plan_window)
}

fn reported_coverage(fleet: &FleetSnapshot, driver: &str) -> Option<(bool, bool)> {
    router_state(fleet, &Policy::default())
        .drivers
        .into_iter()
        .find(|state| state.driver == driver)
        .unwrap()
        .credit_coverage
        .map(|coverage| (coverage.enabled, coverage.available))
}

#[test]
fn missing_credit_observations_are_reported_as_not_covering() {
    // Both switches default on; nothing has been probed.
    let fleet = load_fleet_snapshot(&open_db(), 1_700_000_000).unwrap();
    for driver in ["claude", "codex"] {
        assert_eq!(reported_coverage(&fleet, driver), Some((false, false)), "{driver}");
    }
    assert_eq!(reported_coverage(&fleet, "grok"), None);
}

fn candidate_among_enabled(fleet: &FleetSnapshot, driver: &str) -> Candidate {
    let request = RouteRequest::builder()
        .work_item_id("snapshot-regression")
        .decided_at("2026-12-22T00:00:00Z")
        .mode(DecisionMode::Shadow)
        .work(
            WorkContext::builder()
                .execution_kind(ExecutionKind::TaskImplementation)
                .task_kind(boss_protocol::TaskKind::Task)
                .build(),
        )
        .build();
    route(&request, fleet, &Policy::default())
        .candidates
        .into_iter()
        .find(|c| c.driver == driver)
        .unwrap()
}

fn funded_entry(driver: &str, at: i64) -> DriverQuotaEntry {
    let mut entry = reading(
        driver,
        at,
        vec![percent_window("included", 100.0, Some(at + 86_400), true)],
    );
    if let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome {
        reading.credits = Some(DriverCreditState {
            claude: (driver == "claude").then_some(ClaudeUsageCredits {
                remaining_usd_cents: Some(250),
                payable: Some(true),
            }),
            codex: (driver == "codex").then_some(boss_protocol::CodexCredits {
                unlimited: true,
                payable: true,
            }),
            enabled: Some(true),
            remaining_credits: Some(20_000),
        });
    }
    entry
}

#[test]
fn funded_exhausted_allowances_route_but_disabled_stale_or_refused_ones_do_not() {
    // A fixed historical clock also verifies credit freshness never uses wall time.
    let now = 1_700_000_000;
    for driver in ["claude", "codex", "agy", "agy-3p"] {
        let flag_driver = if driver == "agy-3p" { "agy" } else { driver };
        let db = open_db();
        // One Antigravity probe reports credits for both of its drivers.
        let mut entries = vec![funded_entry(driver, now - 30)];
        if driver == "agy" {
            entries.push(funded_entry("agy-3p", now - 30));
        }
        for entry in &entries {
            insert(&db, entry.clone());
        }
        snapshot_now(&db, now, entries);
        let fleet = load_fleet_snapshot(&db, now).unwrap();
        let window = &fleet.drivers[driver].windows[0];
        assert_eq!(window.used_bps, 10_000);
        assert_eq!(
            window.included_budget,
            if driver == "claude" {
                IncludedBudget::InferredUsedUp
            } else {
                IncludedBudget::UsedUp
            }
        );
        assert!(covered(&fleet, driver), "{driver}");
        assert_eq!(candidate(&fleet, driver).verdict, Verdict::Chosen, "{driver}");
        if driver == "agy" {
            assert!(covered(&fleet, "agy-3p"));
            assert_eq!(candidate(&fleet, "agy-3p").verdict, Verdict::Chosen);
        }
        sql(
            &db,
            &format!(
                "INSERT INTO metadata(key,value) VALUES ('{flag_driver}_credit_aware','false') ON CONFLICT(key) DO UPDATE SET value='false'"
            ),
        );
        let disabled = load_fleet_snapshot(&db, now).unwrap();
        assert!(!covered(&disabled, driver), "{driver}");
        assert_eq!(candidate(&disabled, driver).verdict, Verdict::Rejected);
        sql(
            &db,
            &format!("UPDATE metadata SET value='true' WHERE key='{flag_driver}_credit_aware'"),
        );
        let stale = load_fleet_snapshot(&db, now + 3_601).unwrap();
        assert!(!covered(&stale, driver), "{driver}");
        // The switch is on here, yet the report cannot say so: stale credits
        // arrive as false/false, or as no entry for Antigravity.
        let reported = reported_coverage(&stale, driver);
        assert!(
            matches!(reported, None | Some((false, false))),
            "{driver}: {reported:?}"
        );
        assert_eq!(candidate(&stale, driver).verdict, Verdict::Rejected);
        let raw = format!(
            r#"{{"{driver}":{{"provider_message":"credits exhausted","until_epoch_s":{},"source":{{"FailedRun":{{"execution_id":"refused-run"}}}},"reset_reported":true,"refusal_on_credits":true}}}}"#,
            now + 3600
        );
        db.connect().unwrap().execute("INSERT INTO metadata(key,value) VALUES ('driver_exhaustion',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [&raw]).unwrap();
        assert_eq!(
            candidate(&load_fleet_snapshot(&db, now).unwrap(), driver).verdict,
            Verdict::Rejected
        );
        sql(&db, "DELETE FROM metadata WHERE key='driver_exhaustion'");
        db.record_driver_cli_admission(driver, Some("real CLI refusal"))
            .unwrap();
        assert_eq!(
            candidate(&load_fleet_snapshot(&db, now).unwrap(), driver).verdict,
            Verdict::Rejected
        );
    }
}

#[test]
fn funded_exhausted_driver_keeps_weight_beside_a_driver_with_free_capacity() {
    let now = 1_700_000_000;
    for driver in ["claude", "codex", "agy", "agy-3p"] {
        let other = if driver == "codex" { "claude" } else { "codex" };
        let db = open_db();
        let entry = funded_entry(driver, now - 30);
        insert(&db, entry.clone());
        insert(
            &db,
            reading(
                other,
                now - 30,
                vec![percent_window("free", 10.0, Some(now + 86_400), true)],
            ),
        );
        snapshot_now(&db, now, vec![entry]);
        let mut fleet = load_fleet_snapshot(&db, now).unwrap();
        for (slug, state) in &mut fleet.drivers {
            state.enabled = slug == driver || slug == other;
        }
        assert!(candidate_among_enabled(&fleet, other).weight > 0, "{driver}");
        let funded = candidate_among_enabled(&fleet, driver);
        assert_eq!(funded.rejection, None, "{driver}");
        assert!(funded.weight > 0, "{driver}");
    }
}

#[test]
fn kiro_projection_recovers_without_changing_limiter_metadata() {
    let db = open_db();
    let now = 1_700_000_000;
    let raw = format!(
        r#"{{"limit":1,"occupancy_at_signal":4,"last_signal_epoch_s":{},"next_increase_epoch_s":{},"last_signal":"rate"}}"#,
        now - 100,
        now - 1
    );
    db.connect()
        .unwrap()
        .execute("INSERT INTO metadata(key,value) VALUES ('kiro_concurrency',?1)", [&raw])
        .unwrap();
    let before: String = db
        .connect()
        .unwrap()
        .query_row("SELECT value FROM metadata WHERE key='kiro_concurrency'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let inputs = db.load_router_fleet_inputs(now).unwrap();
    assert_eq!(inputs.kiro_concurrency.unwrap().limit, 2);
    let after: String = db
        .connect()
        .unwrap()
        .query_row("SELECT value FROM metadata WHERE key='kiro_concurrency'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(before.as_bytes(), after.as_bytes());
    db.load_router_fleet_inputs(now + 86_400).unwrap();
    let after_lift: String = db
        .connect()
        .unwrap()
        .query_row("SELECT value FROM metadata WHERE key='kiro_concurrency'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(before.as_bytes(), after_lift.as_bytes());
}

#[test]
fn shared_gemini_usage_is_anchored_to_gemini_window_without_a_third_party_sample() {
    let now = now();
    for third_sample in [
        None,
        Some(unavailable("agy-3p", now - 10)),
        Some(reading(
            "agy-3p",
            now - 100,
            vec![percent_window("third", 20.0, Some(now + 3600), true)],
        )),
    ] {
        let db = open_db();
        insert(
            &db,
            reading(
                "agy",
                now - 2_000,
                vec![percent_window("gemini", 40.0, Some(now + 3600), true)],
            ),
        );
        if let Some(sample) = third_sample {
            insert(&db, sample);
        }
        live_execution(&db, "third live", "agy-3p", now - 300);
        finished_execution(&db, "third finished", "agy-3p", now - 1_000, now - 500);
        let fleet = load_fleet_snapshot(&db, now).unwrap();
        let window = &fleet.drivers["agy"].windows[0];
        assert_eq!(window.status, SampleStatus::Stale);
        assert_eq!(window.worker_seconds_by_consumer.as_ref().unwrap()["agy-3p"], 800);
        // Router must use the allowance's overlap, independent of legacy driver counters.
        let before = candidate(&fleet, "agy");
        let mut changed = fleet.clone();
        changed.drivers.get_mut("agy-3p").unwrap().worker_seconds_since_reading = u64::MAX;
        assert_eq!(before, candidate(&changed, "agy"));
        let window = &mut changed.drivers.get_mut("agy").unwrap().windows[0];
        window.burn_bps_per_worker_hour = Some(30_000);
        window
            .worker_seconds_by_consumer
            .as_mut()
            .unwrap()
            .insert("agy-3p".into(), 800);
        assert_eq!(candidate(&changed, "agy").rejection, Some(Rejection::BudgetStop));
    }
}

#[test]
fn elapsed_kiro_billing_period_is_not_reused_after_failed_probes() {
    let db = open_db();
    let now = boss_engine_router::conservative_date_reset_epoch("2026-12-01").unwrap() + 1;
    insert(&db, kiro_plan(now - 3600, 100.0, 100.0, 100.0, "2026-12-01"));
    insert(&db, unavailable("kiro", now - 30));
    assert!(
        load_fleet_snapshot(&db, now).unwrap().drivers["kiro"]
            .windows
            .is_empty()
    );
}

#[test]
fn inherited_shared_hold_keeps_the_later_deadline_for_identical_text() {
    let db = open_db();
    let now = now();
    snapshot_now(
        &db,
        now,
        vec![
            reading(
                "agy",
                now,
                vec![percent_window("weekly", 100.0, Some(now + 7200), true)],
            ),
            reading(
                "agy-3p",
                now,
                vec![percent_window("weekly", 100.0, Some(now + 3600), true)],
            ),
        ],
    );
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let holds = &fleet.drivers["agy-3p"].holds;
    assert_eq!(holds[0].reason, holds[1].reason);
    assert!(holds.iter().any(|hold| hold.next_eligible_at == Some(now + 7200)));
    assert_eq!(candidate(&fleet, "agy-3p").next_eligible_at, Some(now + 7200));
}

#[test]
fn cli_retry_deadline_uses_the_snapshot_clock() {
    let db = open_db();
    sql(
        &db,
        r#"INSERT INTO metadata(key,value) VALUES ('driver_cli_launch_refusals','{"claude":"retry later"}'), ('driver_cli_launch_retry_after','{"claude":"1700000100"}')"#,
    );
    assert!(
        db.load_router_fleet_inputs(1_700_000_000)
            .unwrap()
            .cli_refusals
            .contains_key("claude")
    );
    assert!(
        !db.load_router_fleet_inputs(1_700_000_100)
            .unwrap()
            .cli_refusals
            .contains_key("claude")
    );
}

#[test]
fn included_budget_tracks_cost_window_and_kiro_amounts_separately_from_dispatch_role() {
    let db = open_db();
    let now = boss_engine_router::conservative_date_reset_epoch("2027-01-01").unwrap() - 86_400;
    insert(
        &db,
        reading(
            "claude",
            now,
            vec![percent_window("cost", 100.0, Some(now + 3600), false)],
        ),
    );
    insert(&db, kiro_plan(now, 100.0, 100.0, 100.0, &kiro_reset_date(now)));
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert_eq!(
        fleet.drivers["claude"].windows[0].included_budget,
        IncludedBudget::InferredUsedUp
    );
    assert_eq!(fleet.drivers["kiro"].windows[0].included_budget, IncludedBudget::UsedUp);
    assert_eq!(fleet.drivers["kiro"].windows[0].role, WindowRole::Pacing);
}
