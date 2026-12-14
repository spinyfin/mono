use boss_engine_router::*;
use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, TaskKind};

fn request() -> RouteRequest {
    RouteRequest::builder()
        .work_item_id("work")
        .decided_at("2026-12-14T00:00:00Z")
        .mode(DecisionMode::Shadow)
        .work(
            WorkContext::builder()
                .execution_kind(ExecutionKind::TaskImplementation)
                .task_kind(TaskKind::Task)
                .build(),
        )
        .signals(
            Signals::builder()
                .effort_level(EffortLevel::Medium)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .build()
}

fn finish_request() -> RouteRequest {
    let mut request = request();
    request.work.execution_kind = ExecutionKind::RevisionImplementation;
    request.work.task_kind = TaskKind::Revision;
    request.work.created_via = "ci-fix:job".into();
    request
}

fn driver(windows: Vec<QuotaWindow>) -> DriverState {
    DriverState {
        enabled: true,
        windows,
        ..DriverState::default()
    }
}

fn enabled() -> DriverState {
    driver(vec![])
}

fn fleet_with(now: i64, drivers: &[(&str, DriverState)]) -> FleetSnapshot {
    let mut fleet = FleetSnapshot {
        now_epoch_s: now,
        drivers: DRIVERS.iter().map(|name| ((*name).to_owned(), enabled())).collect(),
        ..FleetSnapshot::default()
    };
    for (name, state) in drivers {
        fleet.drivers.insert((*name).to_owned(), state.clone());
    }
    fleet
}

fn percent_window(id: &str, allowance: AllowanceId, used_bps: u32, burn: u32, reset: i64) -> QuotaWindow {
    QuotaWindow::builder()
        .id(id)
        .allowance(allowance)
        .used_bps(used_bps)
        .observed_at_epoch_s(1_000)
        .resets_at_epoch_s(reset)
        .status(SampleStatus::Fresh)
        .burn_bps_per_worker_hour(burn)
        .window_minutes(if id.ends_with("5h") { 300 } else { 10_080 })
        .build()
}

fn kiro_window(used_milli: u64, total_milli: u64, burn: u32, date: &str) -> QuotaWindow {
    QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .role(WindowRole::Pacing)
        .used_bps(
            u32::try_from(used_milli.saturating_mul(u64::from(FULL_WINDOW_BPS)) / total_milli.max(1)).unwrap_or(0),
        )
        .credits_used_milli(used_milli)
        .credits_total_milli(total_milli)
        .observed_at_epoch_s(1_000)
        .resets_at_date(date)
        .reset_is_bound(true)
        .status(SampleStatus::Fresh)
        .credit_burn_milli_per_worker_hour(burn)
        .build()
}

fn candidate<'a>(decision: &'a RouteDecision, driver: &str) -> &'a Candidate {
    decision.candidates.iter().find(|c| c.driver == driver).unwrap()
}

fn chosen(decision: &RouteDecision) -> &Choice {
    match &decision.outcome {
        RouteOutcome::Route { route } => route,
        wait => panic!("expected route, got {wait:?}"),
    }
}

#[test]
fn kiro_credit_headroom_is_a_pacing_budget_with_date_only_reset_bounds() {
    let now = 1_700_000_000;
    let date = "2027-01-01";
    let bound = conservative_date_reset_epoch(date).unwrap();
    assert_eq!(bound, 1_798_891_200);
    let fleet = fleet_with(
        now,
        &[("kiro", driver(vec![kiro_window(20_070, 9_326_000, 100, date)]))],
    );
    let request = request();
    let decision = route(&request, &fleet, &Policy::default());
    let kiro = candidate(&decision, "kiro");
    assert_eq!(kiro.band, CapacityBand::Open);
    assert!(kiro.weight > 1, "credit headroom should outweigh bounded admission");
    assert!(kiro.spendable_bps > 9_000);
    assert_eq!(kiro.rejection, None);
    assert!(kiro.next_eligible_at == Some(bound) || kiro.next_eligible_at.is_none());
    assert_eq!(fleet.drivers["kiro"].holds, vec![]);
}

#[test]
fn kiro_plan_exhaustion_is_a_budget_stop_without_a_fabricated_hold() {
    let now = 1_700_000_000;
    let fleet = fleet_with(
        now,
        &[(
            "kiro",
            driver(vec![kiro_window(9_326_000, 9_326_000, 100, "2027-01-01")]),
        )],
    );
    let decision = route(&request(), &fleet, &Policy::default());
    let kiro = candidate(&decision, "kiro");
    assert_eq!(kiro.rejection, Some(Rejection::BudgetStop));
    assert_eq!(kiro.reason.as_deref(), Some("credit budget depleted"));
    assert_eq!(kiro.band, CapacityBand::Held);
    assert!(fleet.drivers["kiro"].holds.is_empty());
    assert_ne!(chosen(&decision).driver, "kiro");
}

#[test]
fn unmeasured_extra_credits_are_not_headroom() {
    let now = 1_700_000_000;
    let mut measured = kiro_window(9_000_000, 9_326_000, 100, "2027-01-01");
    let mut unmeasured = measured.clone();
    unmeasured.extra_credits_milli = 5_000_000;
    unmeasured.extra_credits_measured = false;
    measured.extra_credits_milli = 5_000_000;
    measured.extra_credits_measured = true;
    measured.extra_credits_expiry_epoch_s = Some(now + 86_400);
    let without = candidate(
        &route(
            &request(),
            &fleet_with(now, &[("kiro", driver(vec![unmeasured]))]),
            &Policy::default(),
        ),
        "kiro",
    )
    .spendable_bps;
    let with = candidate(
        &route(
            &request(),
            &fleet_with(now, &[("kiro", driver(vec![measured]))]),
            &Policy::default(),
        ),
        "kiro",
    )
    .spendable_bps;
    assert!(
        with > without,
        "measured extra credits add spendable; unmeasured do not"
    );
}

#[test]
fn stale_kiro_projection_caps_admission_and_does_not_refill_after_the_bound() {
    let date = "2027-01-01";
    let bound = conservative_date_reset_epoch(date).unwrap();
    let mut window = kiro_window(8_000_000, 9_326_000, 0, date);
    window.status = SampleStatus::Stale;
    window.credit_burn_milli_per_worker_hour = None;
    let mut policy = Policy::default();
    policy.capacity.kiro_upper_burn_milli_per_wh = 200_000;
    let mut state = driver(vec![window.clone()]);
    state.worker_seconds_since_reading = 3_600;
    state.running = 1;
    let fleet = fleet_with(bound + 10, &[("kiro", state)]);
    let decision = route(&request(), &fleet, &policy);
    let kiro = candidate(&decision, "kiro");
    assert_ne!(kiro.rejection, Some(Rejection::Held));
    assert!(
        kiro.band == CapacityBand::Paced
            || kiro.rejection == Some(Rejection::AdmissionConsumed)
            || kiro.band == CapacityBand::Held
            || kiro.band == CapacityBand::Reserved
    );
    let mut depleted = window;
    depleted.credits_used_milli = Some(9_326_000);
    depleted.used_bps = FULL_WINDOW_BPS;
    let mut empty = driver(vec![depleted]);
    empty.running = 0;
    let after = route(&request(), &fleet_with(bound + 86_400, &[("kiro", empty)]), &policy);
    let kiro = candidate(&after, "kiro");
    assert_eq!(kiro.rejection, Some(Rejection::BudgetStop));
    assert_eq!(kiro.reason.as_deref(), Some("credit budget depleted"));
}

#[test]
fn bounded_missing_reading_admission_survives_retries_and_ignores_failed_probes() {
    let fleet = fleet_with(1_000, &[]);
    let mut request = request();
    request.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Driver("kiro".into()),
    });
    let first = route(&request, &fleet, &Policy::default());
    let kiro = candidate(&first, "kiro");
    assert!(kiro.capacity_unknown);
    assert!(kiro.bounded_admission);
    assert_eq!(kiro.weight, 1);
    assert_eq!(kiro.rejection, None);
    assert_eq!(chosen(&first).driver, "kiro");
    let mut consumed = fleet.clone();
    consumed.admission = first.admission.clone();
    let retry = route(&request, &consumed, &Policy::default());
    assert_eq!(candidate(&retry, "kiro").rejection, Some(Rejection::AdmissionConsumed));
    match &retry.outcome {
        RouteOutcome::Wait { reason, .. } => {
            assert!(reason.contains("bounded admission used"));
        }
        other => panic!("{other:?}"),
    }
    let mut unchanged = consumed.clone();
    unchanged.drivers.get_mut("kiro").unwrap().windows.push(
        QuotaWindow::builder()
            .id("plan-credits")
            .allowance(AllowanceId::KiroPlan)
            .observed_at_epoch_s(1_000)
            .status(SampleStatus::Fresh)
            .build(),
    );
    assert_eq!(
        candidate(&route(&request, &unchanged, &Policy::default()), "kiro").rejection,
        Some(Rejection::AdmissionConsumed)
    );
    let mut failed = consumed;
    failed.drivers.get_mut("kiro").unwrap().windows.push(
        QuotaWindow::builder()
            .id("plan-credits")
            .allowance(AllowanceId::KiroPlan)
            .status(SampleStatus::Unavailable)
            .build(),
    );
    assert_eq!(
        candidate(&route(&request, &failed, &Policy::default()), "kiro").rejection,
        Some(Rejection::AdmissionConsumed)
    );
}

#[test]
fn reset_sentinel_windows_are_unknown_not_unlimited() {
    let window = QuotaWindow::builder()
        .id("gemini-5h")
        .allowance(AllowanceId::Gemini)
        .used_bps(0)
        .resets_at_epoch_s(0)
        .status(SampleStatus::ResetSentinel)
        .window_minutes(300)
        .build();
    let fleet = fleet_with(2_000, &[("agy", driver(vec![window]))]);
    let decision = route(&request(), &fleet, &Policy::default());
    let agy = candidate(&decision, "agy");
    assert!(agy.capacity_unknown);
    assert!(agy.bounded_admission);
    assert_eq!(agy.weight, 1);
    assert_eq!(agy.spendable_bps, 0);
}

#[test]
fn agy_third_party_requires_both_pools_and_counts_each_worker_once() {
    let now = 1_000;
    let reset = now + 36_000;
    let gemini = percent_window("gemini-weekly", AllowanceId::Gemini, 5_000, 100, reset);
    let third = percent_window("3p-weekly", AllowanceId::ThirdParty, 6_000, 100, reset);
    let mut agy = driver(vec![gemini]);
    agy.running = 2;
    let mut third_party = driver(vec![third]);
    third_party.running = 1;
    let fleet = fleet_with(now, &[("agy", agy), ("agy-3p", third_party)]);
    let decision = route(&request(), &fleet, &Policy::default());
    assert_eq!(candidate(&decision, "agy").weight, 2_000);
    assert_eq!(candidate(&decision, "agy-3p").weight, 2_000);
    assert_eq!(candidate(&decision, "agy").band, CapacityBand::Open);
    assert_eq!(candidate(&decision, "agy-3p").band, CapacityBand::Open);
}

#[test]
fn third_party_hold_leaves_native_gemini_available() {
    let now = 1_000;
    let reset = now + 36_000;
    let gemini = percent_window("gemini-weekly", AllowanceId::Gemini, 1_000, 100, reset);
    let third = percent_window("3p-weekly", AllowanceId::ThirdParty, 1_000, 100, reset);
    let mut third_party = driver(vec![third]);
    third_party.holds.push(Hold {
        reason: "third-party quota".into(),
        next_eligible_at: Some(now + 60),
    });
    let fleet = fleet_with(now, &[("agy", driver(vec![gemini])), ("agy-3p", third_party)]);
    let decision = route(&request(), &fleet, &Policy::default());
    assert_eq!(candidate(&decision, "agy-3p").rejection, Some(Rejection::Held));
    assert_eq!(candidate(&decision, "agy").rejection, None);
    assert_eq!(candidate(&decision, "agy").band, CapacityBand::Open);
}

#[test]
fn gemini_exhaustion_refuses_agy_three_p_while_third_party_exhaustion_does_not_refuse_native() {
    let now = 1_000;
    let reset = now + 36_000;
    let gemini_dead = percent_window("gemini-weekly", AllowanceId::Gemini, FULL_WINDOW_BPS, 100, reset);
    let third = percent_window("3p-weekly", AllowanceId::ThirdParty, 1_000, 100, reset);
    let gemini = percent_window("gemini-weekly", AllowanceId::Gemini, 1_000, 100, reset);
    let third_dead = percent_window("3p-weekly", AllowanceId::ThirdParty, FULL_WINDOW_BPS, 100, reset);
    let gemini_gone = route(
        &request(),
        &fleet_with(
            now,
            &[
                ("agy", driver(vec![gemini_dead])),
                ("agy-3p", driver(vec![third.clone()])),
            ],
        ),
        &Policy::default(),
    );
    assert_eq!(candidate(&gemini_gone, "agy").rejection, Some(Rejection::BudgetStop));
    assert_eq!(candidate(&gemini_gone, "agy-3p").rejection, Some(Rejection::BudgetStop));
    let third_gone = route(
        &request(),
        &fleet_with(
            now,
            &[("agy", driver(vec![gemini])), ("agy-3p", driver(vec![third_dead]))],
        ),
        &Policy::default(),
    );
    assert_eq!(candidate(&third_gone, "agy").rejection, None);
    assert_eq!(candidate(&third_gone, "agy-3p").rejection, Some(Rejection::BudgetStop));
}

#[test]
fn sustainable_below_one_is_paced_and_zero_total_weights_use_defined_fallback() {
    let now = 1_000;
    let mut policy = Policy::default();
    let mut fleet = fleet_with(now, &[]);
    fleet.drivers.get_mut("kiro").unwrap().enabled = false;
    for name in DRIVERS {
        let allowance = match *name {
            "agy" => AllowanceId::Gemini,
            "agy-3p" => AllowanceId::ThirdParty,
            "kiro" => continue,
            "claude" => AllowanceId::Claude,
            "codex" => AllowanceId::Codex,
            "grok" => AllowanceId::Grok,
            _ => continue,
        };
        let id = format!("{name}-weekly");
        // 3.6% left, 0.28%/wh, 66 hours → about 0.2 workers.
        let window = percent_window(&id, allowance, 9_640, 28, now + 66 * 3_600);
        fleet.drivers.get_mut(*name).unwrap().windows = vec![window];
        if *name == "agy-3p" {
            fleet.drivers.get_mut(*name).unwrap().windows.push(percent_window(
                "gemini-weekly",
                AllowanceId::Gemini,
                9_640,
                28,
                now + 66 * 3_600,
            ));
        }
    }
    let start = route(&request(), &fleet, &policy);
    for name in ["claude", "codex", "grok", "agy"] {
        let actual = candidate(&start, name);
        assert_eq!(actual.band, CapacityBand::Paced, "{name}");
        assert_eq!(actual.rejection, None, "{name}");
        assert!(
            actual.weight > 0 && actual.weight < 1_000,
            "{name} weight {}",
            actual.weight
        );
        assert!(actual.spendable_bps > 0, "{name}");
    }
    assert_eq!(start.basis, Basis::Weighted);
    policy.capacity.pacing = true;
    let paced = route(&request(), &fleet, &policy);
    assert!(matches!(paced.outcome, RouteOutcome::Wait { .. }));
    assert_eq!(candidate(&paced, "claude").rejection, Some(Rejection::Paced));
    let finish = route(&finish_request(), &fleet, &policy);
    assert!(matches!(finish.outcome, RouteOutcome::Route { .. }));
    assert_eq!(finish.basis, Basis::Weighted);

    for state in fleet.drivers.values_mut() {
        state.running = 1;
    }
    policy.capacity.pacing = false;
    let zero_free = route(&request(), &fleet, &policy);
    for name in ["claude", "codex", "grok", "agy"] {
        let actual = candidate(&zero_free, name);
        assert_eq!(actual.weight, actual.spendable_bps, "{name}");
        assert!(actual.spendable_bps > 0, "{name}");
    }
    assert_eq!(zero_free.basis, Basis::Weighted);

    for state in fleet.drivers.values_mut() {
        for window in &mut state.windows {
            window.used_bps = 9_000;
            window.burn_bps_per_worker_hour = Some(1);
        }
    }
    policy.capacity.reserve_demand_bps = 1_000;
    let reserved = route(&request(), &fleet, &policy);
    let weights: Vec<u32> = reserved
        .candidates
        .iter()
        .filter(|c| c.verdict != Verdict::Rejected)
        .map(|c| c.weight)
        .collect();
    assert!(weights.iter().all(|w| *w == 1), "{weights:?}");
    assert_eq!(reserved.basis, Basis::Weighted);
}

#[test]
fn metered_use_admits_only_finish_work_without_an_included_candidate() {
    let now = 1_000;
    let reset = now + 86_400;
    let dead = percent_window("claude-week", AllowanceId::Claude, FULL_WINDOW_BPS, 100, reset);
    let live = percent_window("codex-week", AllowanceId::Codex, 1_000, 100, reset);
    let mut policy = Policy::default();
    policy.capacity.metered.insert("claude".into());
    let fleet = fleet_with(
        now,
        &[("claude", driver(vec![dead.clone()])), ("codex", driver(vec![live]))],
    );
    let start = route(&request(), &fleet, &policy);
    assert_eq!(candidate(&start, "claude").rejection, Some(Rejection::Metered));
    assert_eq!(chosen(&start).driver, "codex");
    let mut only_claude = fleet_with(now, &[("claude", driver(vec![dead]))]);
    for name in ["codex", "grok", "agy", "agy-3p", "kiro"] {
        only_claude.drivers.get_mut(name).unwrap().enabled = false;
    }
    let finish = route(&finish_request(), &only_claude, &policy);
    assert_eq!(candidate(&finish, "claude").band, CapacityBand::Metered);
    assert_eq!(chosen(&finish).driver, "claude");
    let background = {
        let mut request = request();
        request.work.execution_kind = ExecutionKind::Progression;
        request
    };
    assert_eq!(
        candidate(&route(&background, &only_claude, &policy), "claude").rejection,
        Some(Rejection::Metered)
    );
}

#[test]
fn policy_digest_changes_when_capacity_parameters_or_fit_change() {
    let mut policy = Policy::default();
    let baseline = policy.digest();
    policy.capacity.pacing = true;
    assert_ne!(policy.digest(), baseline);
    policy.capacity.pacing = false;
    assert_eq!(policy.digest(), baseline);
    policy.capacity.min_burn_rise_bps += 1;
    assert_ne!(policy.digest(), baseline);
    let mut fit = Policy::default();
    fit.fit
        .get_mut(&WorkClass::ReviewSolo)
        .unwrap()
        .groups
        .push(vec!["agy".into()]);
    assert_ne!(fit.digest(), baseline);
}
