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
    let observed = bound - 10 * 86_400;
    let now_before = bound - 5 * 86_400;
    let mut window = kiro_window(2_000_000, 9_326_000, 0, date);
    window.observed_at_epoch_s = observed;
    window.status = SampleStatus::Stale;
    window.credit_burn_milli_per_worker_hour = None;
    let mut policy = Policy::default();
    policy.capacity.kiro_upper_burn_milli_per_wh = 50_000;
    let mut state = driver(vec![window.clone()]);
    state.worker_seconds_since_reading = 3_600;
    state.running = 1;
    let fleet = fleet_with(now_before, &[("kiro", state)]);
    for pacing in [false, true] {
        policy.capacity.pacing = pacing;
        for req in [request(), finish_request()] {
            let decision = route(&req, &fleet, &policy);
            let kiro = candidate(&decision, "kiro");
            assert_eq!(
                kiro.rejection,
                Some(Rejection::StaleCap),
                "stale reading with running=1 must cap admission regardless of pacing={pacing} and work band"
            );
        }
    }

    // While stale with running=0, advancing `now` toward the reset bound must
    // never increase sustainable capacity above the last usable reading's figure.
    policy.capacity.pacing = false;
    let mut idle_state = driver(vec![window.clone()]);
    idle_state.running = 0;
    idle_state.worker_seconds_since_reading = 0;
    let early = candidate(
        &route(
            &request(),
            &fleet_with(observed + 3_600, &[("kiro", idle_state.clone())]),
            &policy,
        ),
        "kiro",
    )
    .weight;
    let late = candidate(
        &route(&request(), &fleet_with(bound - 3_600, &[("kiro", idle_state)]), &policy),
        "kiro",
    )
    .weight;
    assert!(
        late <= early,
        "stale sustainable capacity must not grow as reset approaches: early={early}, late={late}"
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
    assert_eq!(kiro.weight, BOUNDED_ADMISSION_WEIGHT_MILLI);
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
    assert_eq!(agy.weight, BOUNDED_ADMISSION_WEIGHT_MILLI);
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
    fleet.drivers.get_mut("bedrock").unwrap().enabled = false;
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
            window.burn_bps_per_worker_hour = Some(20);
        }
    }
    policy.capacity.reserve_finish_demand_milli_wh_per_active_hour = 1_000;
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
    let fleet = only_drivers(
        fleet_with(
            now,
            &[("claude", driver(vec![dead.clone()])), ("codex", driver(vec![live]))],
        ),
        &["claude", "codex"],
    );
    let start = route(&request(), &fleet, &policy);
    assert_eq!(candidate(&start, "claude").rejection, Some(Rejection::Metered));
    assert_eq!(chosen(&start).driver, "codex");
    let mut only_claude = fleet_with(now, &[("claude", driver(vec![dead]))]);
    for name in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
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
    let mut activity = Policy::default();
    activity.capacity.activity_profile_bps[0] = 5_000;
    assert_ne!(activity.digest(), baseline);
    let mut horizon = Policy::default();
    horizon.capacity.min_sustainable_horizon_secs += 1;
    assert_ne!(horizon.digest(), baseline);
}

#[test]
fn unknown_window_does_not_override_exhausted_or_paced_sibling_window() {
    let now = 1_000;
    let reset = now + 66 * 3_600;
    let sentinel = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(0)
        .resets_at_epoch_s(0)
        .status(SampleStatus::ResetSentinel)
        .window_minutes(300)
        .build();
    let exhausted = percent_window("claude-weekly", AllowanceId::Claude, FULL_WINDOW_BPS, 100, reset);
    let fleet_dead = fleet_with(now, &[("claude", driver(vec![exhausted, sentinel.clone()]))]);
    let dead_decision = route(&request(), &fleet_dead, &Policy::default());
    let claude_dead = candidate(&dead_decision, "claude");
    assert_eq!(claude_dead.rejection, Some(Rejection::BudgetStop));
    assert_eq!(claude_dead.band, CapacityBand::Held);
    assert_eq!(claude_dead.next_eligible_at, Some(reset));

    let paced = percent_window("claude-weekly", AllowanceId::Claude, 9_640, 28, reset);
    let fleet_paced = fleet_with(now, &[("claude", driver(vec![paced, sentinel]))]);
    let mut policy = Policy::default();
    policy.capacity.pacing = true;
    let paced_start = route(&request(), &fleet_paced, &policy);
    let claude_start = candidate(&paced_start, "claude");
    assert_eq!(claude_start.band, CapacityBand::Paced);
    assert_eq!(claude_start.rejection, Some(Rejection::Paced));
    let paced_finish = route(&finish_request(), &fleet_paced, &policy);
    let claude_finish = candidate(&paced_finish, "claude");
    assert_eq!(claude_finish.band, CapacityBand::Paced);
    assert!(claude_finish.bounded_admission);
    assert_eq!(claude_finish.rejection, None);
}

#[test]
fn unknown_third_party_pool_does_not_override_exhausted_or_paced_gemini_pool() {
    let now = 1_000;
    let reset = now + 66 * 3_600;
    let third_missing = QuotaWindow::builder()
        .id("3p-weekly")
        .allowance(AllowanceId::ThirdParty)
        .status(SampleStatus::Unavailable)
        .build();
    let gemini_dead = percent_window("gemini-weekly", AllowanceId::Gemini, FULL_WINDOW_BPS, 100, reset);
    let fleet_dead = fleet_with(
        now,
        &[
            ("agy", driver(vec![gemini_dead])),
            ("agy-3p", driver(vec![third_missing.clone()])),
        ],
    );
    let decision = route(&request(), &fleet_dead, &Policy::default());
    assert_eq!(candidate(&decision, "agy-3p").rejection, Some(Rejection::BudgetStop));

    let gemini_paced = percent_window("gemini-weekly", AllowanceId::Gemini, 9_640, 28, reset);
    let fleet_paced = fleet_with(
        now,
        &[
            ("agy", driver(vec![gemini_paced])),
            ("agy-3p", driver(vec![third_missing])),
        ],
    );
    let mut policy = Policy::default();
    policy.capacity.pacing = true;
    let start = route(&request(), &fleet_paced, &policy);
    assert_eq!(candidate(&start, "agy-3p").band, CapacityBand::Paced);
    assert_eq!(candidate(&start, "agy-3p").rejection, Some(Rejection::Paced));
    let finish = route(&finish_request(), &fleet_paced, &policy);
    assert_eq!(candidate(&finish, "agy-3p").band, CapacityBand::Paced);
    assert!(candidate(&finish, "agy-3p").bounded_admission);
    assert_eq!(candidate(&finish, "agy-3p").rejection, None);
}

#[test]
fn demand_reserve_shrinks_with_reset_horizon_and_activity_profile() {
    let now = 345_600; // Mon 1970-01-05 00:00:00 UTC (hour_of_week = 0)
    let mut policy = Policy::default();
    policy.capacity.reserve_finish_demand_milli_wh_per_active_hour = 1_000;
    policy.capacity.reserve_margin_bps = 2_500;

    let far = percent_window("claude-weekly", AllowanceId::Claude, 2_000, 100, now + 20 * 3_600);
    let near = percent_window("claude-weekly", AllowanceId::Claude, 2_000, 100, now + 2 * 3_600);
    let far_spendable = candidate(
        &route(
            &request(),
            &fleet_with(now, &[("claude", driver(vec![far.clone()]))]),
            &policy,
        ),
        "claude",
    )
    .spendable_bps;
    let near_spendable = candidate(
        &route(&request(), &fleet_with(now, &[("claude", driver(vec![near]))]), &policy),
        "claude",
    )
    .spendable_bps;
    assert!(
        near_spendable > far_spendable,
        "reserve must shrink as reset approaches: near={near_spendable}, far={far_spendable}"
    );
    assert_eq!(policy.capacity.reserve_bps(AllowanceId::Claude, 100, 0), 0);

    // Half-active profile halves active_seconds_until, doubling sustainable capacity and halving reserve.
    let mut half_active = policy.clone();
    half_active.capacity.activity_profile_bps = vec![5_000; HOURS_PER_WEEK];
    assert_eq!(
        active_seconds_until(now, now + 20 * 3_600, &half_active.capacity.activity_profile_bps),
        10 * 3_600
    );
    let uniform_cand = candidate(
        &route(
            &request(),
            &fleet_with(now, &[("claude", driver(vec![far.clone()]))]),
            &policy,
        ),
        "claude",
    )
    .clone();
    let half_cand = candidate(
        &route(
            &request(),
            &fleet_with(now, &[("claude", driver(vec![far]))]),
            &half_active,
        ),
        "claude",
    )
    .clone();
    assert!(half_cand.spendable_bps > uniform_cand.spendable_bps);
    assert!(half_cand.weight > uniform_cand.weight);
}

#[test]
fn bounded_admission_ledger_renewal_requires_fresh_increase_on_same_window_after_observe_interval() {
    let params = CapacityParams::uncalibrated();
    let base_5h = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_440)
        .observed_at_epoch_s(1_000)
        .status(SampleStatus::Fresh)
        .build();
    let ledger = BoundedAdmissionLedger::default().consume(AllowanceId::Claude, &[&base_5h], 1_000);
    assert!(!ledger.available(AllowanceId::Claude, 0));

    // Different window with higher used_bps must not renew.
    let other_window = QuotaWindow::builder()
        .id("claude-weekly")
        .allowance(AllowanceId::Claude)
        .used_bps(9_800)
        .observed_at_epoch_s(3_000)
        .status(SampleStatus::Fresh)
        .build();
    let after_other = ledger.observe(AllowanceId::Claude, &[&other_window], &params);
    assert!(!after_other.available(AllowanceId::Claude, 0));

    // Downward dip followed by rebound below consumption baseline must not renew.
    let dip = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_360)
        .observed_at_epoch_s(2_000)
        .status(SampleStatus::Fresh)
        .build();
    let after_dip = ledger.observe(AllowanceId::Claude, &[&dip], &params);
    assert!(!after_dip.available(AllowanceId::Claude, 0));
    let rebound = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_400)
        .observed_at_epoch_s(3_500)
        .status(SampleStatus::Fresh)
        .build();
    let after_rebound = after_dip.observe(AllowanceId::Claude, &[&rebound], &params);
    assert!(!after_rebound.available(AllowanceId::Claude, 0));

    // Fresh increase BEFORE admission_observe_secs must not renew.
    let too_early = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_500)
        .observed_at_epoch_s(1_000 + params.admission_observe_secs - 1)
        .status(SampleStatus::Fresh)
        .build();
    let after_early = ledger.observe(AllowanceId::Claude, &[&too_early], &params);
    assert!(!after_early.available(AllowanceId::Claude, 0));

    // Stale increase AFTER admission_observe_secs must not renew.
    let stale_increase = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_600)
        .observed_at_epoch_s(1_000 + params.admission_observe_secs + 100)
        .status(SampleStatus::Stale)
        .build();
    let after_stale = ledger.observe(AllowanceId::Claude, &[&stale_increase], &params);
    assert!(!after_stale.available(AllowanceId::Claude, 0));

    // Fresh increase on the SAME window AFTER admission_observe_secs DOES renew.
    let fresh_increase = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_500)
        .observed_at_epoch_s(1_000 + params.admission_observe_secs)
        .status(SampleStatus::Fresh)
        .build();
    let renewed = after_rebound.observe(AllowanceId::Claude, &[&fresh_increase], &params);
    assert!(renewed.available(AllowanceId::Claude, 0));
}

#[test]
fn kiro_missing_credit_usage_is_unknown_even_when_stale() {
    let now = 1_700_000_000;
    let missing_used = QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .used_bps(100)
        .credits_total_milli(9_326_000)
        .observed_at_epoch_s(now - 3_600)
        .resets_at_date("2027-01-01")
        .reset_is_bound(true)
        .status(SampleStatus::Stale)
        .credit_burn_milli_per_worker_hour(100_000)
        .build();
    let decision = route(
        &request(),
        &fleet_with(now, &[("kiro", driver(vec![missing_used]))]),
        &Policy::default(),
    );
    let kiro = candidate(&decision, "kiro");
    assert!(kiro.capacity_unknown);
    assert!(kiro.bounded_admission);
    assert_eq!(kiro.weight, BOUNDED_ADMISSION_WEIGHT_MILLI);
}

#[test]
fn kiro_measured_extra_credits_require_unexpired_expiry_and_extend_budget_past_plan_total() {
    let now = 1_700_000_000;
    let mut full_plan = kiro_window(9_326_000, 9_326_000, 100_000, "2027-01-01");
    full_plan.extra_credits_milli = 2_000_000;
    full_plan.extra_credits_measured = true;

    // Missing expiry must be ignored -> budget stop.
    let no_expiry = route(
        &request(),
        &fleet_with(now, &[("kiro", driver(vec![full_plan.clone()]))]),
        &Policy::default(),
    );
    assert_eq!(candidate(&no_expiry, "kiro").rejection, Some(Rejection::BudgetStop));

    // Expired extra credits must be ignored -> budget stop.
    let mut expired = full_plan.clone();
    expired.extra_credits_expiry_epoch_s = Some(now);
    let exp_decision = route(
        &request(),
        &fleet_with(now, &[("kiro", driver(vec![expired]))]),
        &Policy::default(),
    );
    assert_eq!(candidate(&exp_decision, "kiro").rejection, Some(Rejection::BudgetStop));

    // Unexpired extra credits keep Kiro admissible even though plan pool is at 100%.
    let mut unexpired = full_plan;
    unexpired.extra_credits_expiry_epoch_s = Some(now + 86_400);
    let live = route(
        &request(),
        &fleet_with(now, &[("kiro", driver(vec![unexpired.clone()]))]),
        &Policy::default(),
    );
    let kiro_live = candidate(&live, "kiro");
    assert_eq!(kiro_live.rejection, None);
    assert!(kiro_live.spendable_bps > 0);

    // Stale projection draws down the extra credits and stops once plan + extra are exhausted.
    let mut stale_extras = unexpired;
    stale_extras.status = SampleStatus::Stale;
    stale_extras.observed_at_epoch_s = now - 3_600;
    let mut state = driver(vec![stale_extras]);
    state.worker_seconds_since_reading = 25 * 3_600; // 25h * 100k = 2.5M > 2.0M extras
    let drained = route(&request(), &fleet_with(now, &[("kiro", state)]), &Policy::default());
    assert_eq!(candidate(&drained, "kiro").rejection, Some(Rejection::BudgetStop));
}

#[test]
fn extra_auxiliary_gemini_hours_cannot_increase_gemini_capacity() {
    let now = 10_000;
    let reset = now + 36_000;
    let gemini = QuotaWindow::builder()
        .id("gemini-weekly")
        .allowance(AllowanceId::Gemini)
        .used_bps(5_000)
        .observed_at_epoch_s(now)
        .resets_at_epoch_s(reset)
        .status(SampleStatus::Fresh)
        .window_minutes(10_080)
        .build();
    let third = percent_window("3p-weekly", AllowanceId::ThirdParty, 1_000, 100, reset);
    let mut base_fleet = fleet_with(
        now,
        &[
            ("agy", driver(vec![gemini.clone()])),
            ("agy-3p", driver(vec![third.clone()])),
        ],
    );
    base_fleet.burn_intervals.push(
        BurnInterval::builder()
            .allowance(AllowanceId::Gemini)
            .window_id("gemini-weekly")
            .start_epoch_s(1_000)
            .end_epoch_s(4_600)
            .start_used_bps(1_000)
            .end_used_bps(1_300)
            .native_worker_seconds(3_600)
            .build(),
    );
    let mut aux_fleet = base_fleet.clone();
    aux_fleet.burn_intervals[0].auxiliary_worker_seconds = 9 * 3_600;
    let base_decision = route(&request(), &base_fleet, &Policy::default());
    let aux_decision = route(&request(), &aux_fleet, &Policy::default());
    assert!(candidate(&aux_decision, "agy").weight <= candidate(&base_decision, "agy").weight);
    assert!(candidate(&aux_decision, "agy-3p").weight <= candidate(&base_decision, "agy-3p").weight);
}

#[test]
fn open_band_rejects_background_work_when_queued_finish_and_start_fill_free_capacity() {
    let now = 1_000;
    let reset = now + 36_000; // 10h; 2000 bps spendable at 100 bps/wh = 2.0 sustainable workers
    let window = percent_window("claude-weekly", AllowanceId::Claude, 8_000, 100, reset);
    let mut claude = driver(vec![window]);
    claude.queued_finish = 1;
    claude.queued_start = 1;
    let fleet = fleet_with(now, &[("claude", claude.clone())]);
    let mut policy = Policy::default();
    policy.capacity.pacing = true;
    let mut bg = request();
    bg.work.execution_kind = ExecutionKind::Progression;
    let blocked = route(&bg, &fleet, &policy);
    assert_eq!(candidate(&blocked, "claude").rejection, Some(Rejection::Paced));
    // Start work is still admitted on the Open allowance.
    assert_eq!(candidate(&route(&request(), &fleet, &policy), "claude").rejection, None);

    // With queued_finish + queued_start = 1 < 2.0 free capacity, background work is admitted.
    claude.queued_start = 0;
    let allowed = route(&bg, &fleet_with(now, &[("claude", claude)]), &policy);
    assert_eq!(candidate(&allowed, "claude").rejection, None);
}

#[test]
fn budget_stop_with_metered_off_admits_nothing_with_or_without_pacing() {
    let now = 1_000;
    let reset = now + 86_400;
    let mut fleet = fleet_with(now, &[]);
    fleet.drivers.get_mut("bedrock").unwrap().enabled = false;
    for (name, allowance) in [
        ("claude", AllowanceId::Claude),
        ("codex", AllowanceId::Codex),
        ("grok", AllowanceId::Grok),
        ("agy", AllowanceId::Gemini),
        ("agy-3p", AllowanceId::ThirdParty),
        ("kiro", AllowanceId::KiroPlan),
    ] {
        let win = if allowance == AllowanceId::KiroPlan {
            kiro_window(9_326_000, 9_326_000, 100_000, "2027-01-01")
        } else {
            percent_window(&format!("{name}-weekly"), allowance, FULL_WINDOW_BPS, 100, reset)
        };
        fleet.drivers.get_mut(name).unwrap().windows = vec![win];
    }
    let mut bg = request();
    bg.work.execution_kind = ExecutionKind::Progression;
    for pacing in [false, true] {
        let mut policy = Policy::default();
        policy.capacity.pacing = pacing;
        for req in [request(), finish_request(), bg.clone()] {
            let decision = route(&req, &fleet, &policy);
            assert!(
                matches!(decision.outcome, RouteOutcome::Wait { .. }),
                "depleted budget with metered off must Wait (pacing={pacing}, band={:?})",
                req.work.band()
            );
            for name in DRIVERS {
                if *name == "bedrock" {
                    continue;
                }
                assert_eq!(candidate(&decision, name).rejection, Some(Rejection::BudgetStop));
            }
        }
    }
}

#[test]
fn metered_use_and_finish_hold_behavior() {
    let now = 1_000;
    let soon_reset = now + 600; // within 30m finish_hold_secs
    let far_reset = now + 86_400; // outside finish_hold_secs
    let dead_far = percent_window("claude-week", AllowanceId::Claude, FULL_WINDOW_BPS, 100, far_reset);
    let dead_soon = percent_window("claude-week", AllowanceId::Claude, FULL_WINDOW_BPS, 100, soon_reset);
    let live = percent_window("codex-week", AllowanceId::Codex, 1_000, 100, far_reset);
    let mut policy = Policy::default();
    policy.capacity.metered.insert("claude".into());

    // Finish work with BOTH metered and included-budget candidate chooses included.
    let mut both_fleet = fleet_with(
        now,
        &[
            ("claude", driver(vec![dead_far.clone()])),
            ("codex", driver(vec![live])),
        ],
    );
    for name in ["grok", "agy", "agy-3p", "kiro", "bedrock"] {
        both_fleet.drivers.get_mut(name).unwrap().enabled = false;
    }
    let finish_both = route(&finish_request(), &both_fleet, &policy);
    assert_eq!(candidate(&finish_both, "claude").rejection, Some(Rejection::Metered));
    assert_eq!(chosen(&finish_both).driver, "codex");

    // Start work with ONLY a metered candidate waits.
    let mut only_claude_far = fleet_with(now, &[("claude", driver(vec![dead_far]))]);
    for name in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
        only_claude_far.drivers.get_mut(name).unwrap().enabled = false;
    }
    let start_metered = route(&request(), &only_claude_far, &policy);
    assert_eq!(candidate(&start_metered, "claude").rejection, Some(Rejection::Metered));
    assert!(matches!(start_metered.outcome, RouteOutcome::Wait { .. }));

    // Finish work with reset WITHIN finish_hold_secs waits for reset instead of metered.
    let mut only_claude_soon = fleet_with(now, &[("claude", driver(vec![dead_soon]))]);
    for name in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
        only_claude_soon.drivers.get_mut(name).unwrap().enabled = false;
    }
    let held_for_reset = route(&finish_request(), &only_claude_soon, &policy);
    assert_eq!(candidate(&held_for_reset, "claude").rejection, Some(Rejection::Metered));
    assert_eq!(
        held_for_reset.outcome,
        RouteOutcome::Wait {
            reason: "no admissible candidate; see candidate verdicts".into(),
            next_eligible_at: Some(soon_reset),
        }
    );

    // Critical finish work bypasses finish_hold_secs and takes metered.
    let mut critical_finish = finish_request();
    critical_finish.work.critical = true;
    let crit_decision = route(&critical_finish, &only_claude_soon, &policy);
    assert_eq!(chosen(&crit_decision).driver, "claude");
    assert_eq!(candidate(&crit_decision, "claude").band, CapacityBand::Metered);

    // Owner-pinned metered candidate bypasses finish_hold_secs.
    let mut pinned_finish = finish_request();
    pinned_finish.pins.push(Pin {
        source: PinSource::Owner,
        target: PinTarget::Driver("claude".into()),
    });
    let pinned_decision = route(&pinned_finish, &only_claude_soon, &policy);
    assert_eq!(chosen(&pinned_decision).driver, "claude");
}

#[test]
fn next_eligible_at_uses_latest_blocking_window_and_ignores_open_windows() {
    let now = 1_000;
    let soon = now + 600; // 10 min (within 30m finish_hold_secs)
    let far = now + 3 * 86_400; // 3 days

    // Weekly exhausted (far) + 5h Open (soon): blocking reset is far, NOT soon.
    let weekly_dead = percent_window("claude-weekly", AllowanceId::Claude, FULL_WINDOW_BPS, 100, far);
    let five_h_open = percent_window("claude-5h", AllowanceId::Claude, 1_000, 100, soon);
    let mut only_claude = fleet_with(now, &[("claude", driver(vec![weekly_dead.clone(), five_h_open]))]);
    for name in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
        only_claude.drivers.get_mut(name).unwrap().enabled = false;
    }
    let stopped = route(&request(), &only_claude, &Policy::default());
    assert_eq!(candidate(&stopped, "claude").next_eligible_at, Some(far));

    // With metered on, finish work is NOT held for the non-blocking 10m 5h reset.
    let mut metered_policy = Policy::default();
    metered_policy.capacity.metered.insert("claude".into());
    let metered_finish = route(&finish_request(), &only_claude, &metered_policy);
    assert_eq!(chosen(&metered_finish).driver, "claude");

    // Both 5h (soon) and weekly (far) exhausted -> latest blocking reset (far).
    let five_h_dead = percent_window("claude-5h", AllowanceId::Claude, FULL_WINDOW_BPS, 100, soon);
    let both_dead = fleet_with(
        now,
        &[("claude", driver(vec![weekly_dead.clone(), five_h_dead.clone()]))],
    );
    assert_eq!(
        candidate(&route(&request(), &both_dead, &Policy::default()), "claude").next_eligible_at,
        Some(far)
    );

    // One blocking window with unknown reset -> None.
    let mut no_reset_dead = weekly_dead;
    no_reset_dead.resets_at_epoch_s = None;
    let unknown_reset = fleet_with(now, &[("claude", driver(vec![no_reset_dead, five_h_dead]))]);
    assert_eq!(
        candidate(&route(&request(), &unknown_reset, &Policy::default()), "claude").next_eligible_at,
        None
    );

    // Across two exhausted candidates, Wait.next_eligible_at takes the minimum.
    let claude_3h = percent_window("claude-w", AllowanceId::Claude, FULL_WINDOW_BPS, 100, now + 3 * 3_600);
    let codex_1h = percent_window("codex-w", AllowanceId::Codex, FULL_WINDOW_BPS, 100, now + 3_600);
    let mut two_dead = fleet_with(
        now,
        &[("claude", driver(vec![claude_3h])), ("codex", driver(vec![codex_1h]))],
    );
    for name in ["grok", "agy", "agy-3p", "kiro", "bedrock"] {
        two_dead.drivers.get_mut(name).unwrap().enabled = false;
    }
    let wait = route(&request(), &two_dead, &Policy::default());
    assert_eq!(
        wait.outcome,
        RouteOutcome::Wait {
            reason: "included budget depleted".into(),
            next_eligible_at: Some(now + 3_600),
        }
    );
}

fn only_drivers(mut fleet: FleetSnapshot, keep: &[&str]) -> FleetSnapshot {
    for name in DRIVERS {
        if !keep.contains(name) {
            fleet.drivers.get_mut(*name).unwrap().enabled = false;
        }
    }
    fleet
}

#[test]
fn observation_interval_is_measured_from_admission_not_baseline_sample() {
    let params = CapacityParams::uncalibrated();
    let baseline = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_440)
        .observed_at_epoch_s(1_000)
        .status(SampleStatus::Fresh)
        .build();
    let admitted_at = 4_600;
    let ledger = BoundedAdmissionLedger::default().consume(AllowanceId::Claude, &[&baseline], admitted_at);
    let just_after = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_600)
        .observed_at_epoch_s(admitted_at + 10)
        .status(SampleStatus::Fresh)
        .build();
    assert!(
        !ledger
            .observe(AllowanceId::Claude, &[&just_after], &params)
            .available(AllowanceId::Claude, 0)
    );
    let after_lag = QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(9_600)
        .observed_at_epoch_s(admitted_at + params.admission_observe_secs)
        .status(SampleStatus::Fresh)
        .build();
    assert!(
        ledger
            .observe(AllowanceId::Claude, &[&after_lag], &params)
            .available(AllowanceId::Claude, 0)
    );
}

#[test]
fn period_rollover_with_lower_usage_renews_consumed_admission() {
    let params = CapacityParams::uncalibrated();
    let old_period = QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .used_bps(9_650)
        .credits_used_milli(9_000_000)
        .credits_total_milli(9_326_000)
        .observed_at_epoch_s(1_000)
        .resets_at_date("2027-01-01")
        .status(SampleStatus::Fresh)
        .build();
    let ledger = BoundedAdmissionLedger::default().consume(AllowanceId::KiroPlan, &[&old_period], 1_000);
    let rolled = QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .used_bps(20)
        .credits_used_milli(20_000)
        .credits_total_milli(9_326_000)
        .observed_at_epoch_s(1_000 + params.admission_observe_secs)
        .resets_at_date("2027-02-01")
        .status(SampleStatus::Fresh)
        .build();
    assert!(
        ledger
            .observe(AllowanceId::KiroPlan, &[&rolled], &params)
            .available(AllowanceId::KiroPlan, 0)
    );
}

#[test]
fn consume_without_credits_rebases_on_typed_credit_readings() {
    let params = CapacityParams::uncalibrated();
    let missing = QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .used_bps(100)
        .observed_at_epoch_s(1_000)
        .resets_at_date("2027-01-01")
        .status(SampleStatus::Fresh)
        .build();
    let ledger = BoundedAdmissionLedger::default().consume(AllowanceId::KiroPlan, &[&missing], 1_000);
    let typed = QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .used_bps(100)
        .credits_used_milli(20_000)
        .credits_total_milli(9_326_000)
        .observed_at_epoch_s(1_000 + params.admission_observe_secs)
        .resets_at_date("2027-01-01")
        .status(SampleStatus::Fresh)
        .build();
    let rebased = ledger.observe(AllowanceId::KiroPlan, &[&typed], &params);
    assert!(!rebased.available(AllowanceId::KiroPlan, 0));
    assert_eq!(
        rebased.entries[&AllowanceId::KiroPlan].baselines["plan-credits"].credits_used_milli,
        Some(20_000)
    );
    let rise = QuotaWindow::builder()
        .id("plan-credits")
        .allowance(AllowanceId::KiroPlan)
        .used_bps(120)
        .credits_used_milli(21_000)
        .credits_total_milli(9_326_000)
        .observed_at_epoch_s(1_000 + params.admission_observe_secs)
        .resets_at_date("2027-01-01")
        .status(SampleStatus::Fresh)
        .build();
    assert!(
        rebased
            .observe(AllowanceId::KiroPlan, &[&rise], &params)
            .available(AllowanceId::KiroPlan, 0)
    );
}

#[test]
fn bounded_admission_weight_matches_one_milli_worker() {
    let now = 1_000;
    let reset = now + 36_000;
    let claude = percent_window("claude-weekly", AllowanceId::Claude, 8_000, 100, reset);
    let fleet = only_drivers(
        fleet_with(now, &[("claude", driver(vec![claude])), ("kiro", enabled())]),
        &["claude", "kiro"],
    );
    let decision = route(&request(), &fleet, &Policy::default());
    assert_eq!(candidate(&decision, "claude").weight, 2_000);
    assert_eq!(candidate(&decision, "kiro").weight, BOUNDED_ADMISSION_WEIGHT_MILLI);
    assert!(candidate(&decision, "kiro").bounded_admission);
}

#[test]
fn paced_finish_weights_use_remaining_spendable_not_free_workers() {
    let now = 1_000;
    let reset = now + 36_000;
    let mut policy = Policy::default();
    policy.capacity.pacing = true;
    let mut codex = driver(vec![percent_window(
        "codex-weekly",
        AllowanceId::Codex,
        5_000,
        500,
        reset,
    )]);
    codex.running = 1;
    let fleet = only_drivers(
        fleet_with(
            now,
            &[
                (
                    "claude",
                    driver(vec![percent_window(
                        "claude-weekly",
                        AllowanceId::Claude,
                        9_800,
                        100,
                        reset,
                    )]),
                ),
                ("codex", codex),
            ],
        ),
        &["claude", "codex"],
    );
    let start = route(&request(), &fleet, &policy);
    assert_eq!(candidate(&start, "claude").rejection, Some(Rejection::Paced));
    let finish = route(&finish_request(), &fleet, &policy);
    let claude = candidate(&finish, "claude");
    let codex = candidate(&finish, "codex");
    assert_eq!(claude.band, CapacityBand::Paced);
    assert_eq!(codex.band, CapacityBand::Paced);
    assert_eq!(claude.weight, claude.spendable_bps);
    assert_eq!(codex.weight, codex.spendable_bps);
    assert!(codex.spendable_bps > claude.spendable_bps);
    assert!(codex.weight > claude.weight);
}

#[test]
fn zero_activity_until_reset_does_not_mint_unlimited_capacity() {
    let now = 345_600;
    let mut policy = Policy::default();
    policy.capacity.activity_profile_bps = vec![0; HOURS_PER_WEEK];
    let window = percent_window("claude-weekly", AllowanceId::Claude, 9_500, 815, now + 2 * 3_600);
    let fleet = only_drivers(fleet_with(now, &[("claude", driver(vec![window]))]), &["claude"]);
    let decision = route(&request(), &fleet, &policy);
    let claude = candidate(&decision, "claude");
    assert_eq!(
        active_seconds_until(now, now + 2 * 3_600, &policy.capacity.activity_profile_bps),
        0
    );
    assert!(
        claude.weight < 10_000,
        "idle remainder must use the policy horizon floor, got {}",
        claude.weight
    );
    assert_eq!(claude.weight, 613);
}

#[test]
fn extra_auxiliary_hours_without_native_cannot_raise_gemini_capacity() {
    let now = 10_000;
    let reset = now + 36_000;
    let gemini = QuotaWindow::builder()
        .id("gemini-weekly")
        .allowance(AllowanceId::Gemini)
        .used_bps(5_000)
        .observed_at_epoch_s(now)
        .resets_at_epoch_s(reset)
        .status(SampleStatus::Fresh)
        .window_minutes(10_080)
        .build();
    let third = percent_window("3p-weekly", AllowanceId::ThirdParty, 1_000, 100, reset);
    let mut one_hour = fleet_with(
        now,
        &[
            ("agy", driver(vec![gemini.clone()])),
            ("agy-3p", driver(vec![third.clone()])),
        ],
    );
    one_hour.burn_intervals.push(
        BurnInterval::builder()
            .allowance(AllowanceId::Gemini)
            .window_id("gemini-weekly")
            .start_epoch_s(1_000)
            .end_epoch_s(4_600)
            .start_used_bps(1_000)
            .end_used_bps(1_300)
            .native_worker_seconds(0)
            .auxiliary_worker_seconds(3_600)
            .build(),
    );
    let mut nine_hours = one_hour.clone();
    nine_hours.burn_intervals[0].auxiliary_worker_seconds = 9 * 3_600;
    let one = route(&request(), &one_hour, &Policy::default());
    let nine = route(&request(), &nine_hours, &Policy::default());
    assert!(candidate(&nine, "agy").weight <= candidate(&one, "agy").weight);
    assert!(candidate(&nine, "agy-3p").weight <= candidate(&one, "agy-3p").weight);
}

#[test]
fn bedrock_is_pay_per_token_admitted_up_to_cap_and_held_at_cap() {
    assert!(DRIVERS.contains(&"bedrock"));
    assert_eq!(AllowanceId::bindings("bedrock"), &[AllowanceId::BedrockPayPerToken]);
    assert!(AllowanceId::BedrockPayPerToken.is_pay_per_token());
    assert_eq!(AllowanceId::BedrockPayPerToken.consumers(), &["bedrock"]);

    let now = 10_000;
    let policy = Policy::default();
    let req = request();

    // Admitted up to its concurrency cap (0/3, 1/3, 2/3) and never capacity-unknown.
    for occupancy in 0..3 {
        let mut bedrock_state = enabled();
        bedrock_state.concurrency = Some(ConcurrencyCap {
            limit: 3,
            occupancy,
            next_eligible_at: Some(now + 60),
            reason: Some("Bedrock concurrency cap reached (3/3)".into()),
        });
        let fleet = fleet_with(now, &[("bedrock", bedrock_state)]);
        let decision = route(&req, &fleet, &policy);
        let bedrock = candidate(&decision, "bedrock");
        assert_eq!(bedrock.band, CapacityBand::Open, "occupancy={occupancy}");
        assert_eq!(bedrock.rejection, None, "occupancy={occupancy}");
        assert!(!bedrock.capacity_unknown, "occupancy={occupancy}");
        assert!(!bedrock.bounded_admission, "occupancy={occupancy}");
        assert_eq!(bedrock.weight, (3 - occupancy) * 1_000, "occupancy={occupancy}");
        assert!(
            !decision
                .admission
                .entries
                .contains_key(&AllowanceId::BedrockPayPerToken),
            "pay-per-token must not consume bounded admission ledger"
        );
    }

    // Held at the cap (3/3).
    let mut at_cap = enabled();
    at_cap.concurrency = Some(ConcurrencyCap {
        limit: 3,
        occupancy: 3,
        next_eligible_at: Some(now + 60),
        reason: Some("Bedrock concurrency cap reached (3/3)".into()),
    });
    let held_decision = route(&req, &fleet_with(now, &[("bedrock", at_cap)]), &policy);
    let bedrock_held = candidate(&held_decision, "bedrock");
    assert_eq!(bedrock_held.band, CapacityBand::Held);
    assert_eq!(bedrock_held.rejection, Some(Rejection::Held));
    assert!(!bedrock_held.capacity_unknown);
    assert_eq!(bedrock_held.next_eligible_at, Some(now + 60));

    // Uncapped Bedrock (cap flag disabled) is still admitted and never unknown.
    let uncapped_decision = route(&req, &fleet_with(now, &[("bedrock", enabled())]), &policy);
    let bedrock_uncapped = candidate(&uncapped_decision, "bedrock");
    assert_eq!(bedrock_uncapped.band, CapacityBand::Open);
    assert_eq!(bedrock_uncapped.rejection, None);
    assert!(!bedrock_uncapped.capacity_unknown);
    assert!(!bedrock_uncapped.bounded_admission);
    assert_eq!(bedrock_uncapped.spendable_bps, FULL_WINDOW_BPS);

    // Throttle hold (429 escalation) holds Bedrock even when concurrency headroom exists.
    let mut throttled = enabled();
    throttled.concurrency = Some(ConcurrencyCap {
        limit: 3,
        occupancy: 0,
        next_eligible_at: None,
        reason: None,
    });
    throttled.holds.push(Hold {
        reason: "bedrock 429 throttling backoff".into(),
        next_eligible_at: Some(now + 120),
    });
    let throttled_decision = route(&req, &fleet_with(now, &[("bedrock", throttled)]), &policy);
    let bedrock_throttled = candidate(&throttled_decision, "bedrock");
    assert_eq!(bedrock_throttled.band, CapacityBand::Held);
    assert_eq!(bedrock_throttled.rejection, Some(Rejection::Held));
    assert_eq!(bedrock_throttled.next_eligible_at, Some(now + 120));
    assert!(
        bedrock_throttled
            .reason
            .as_deref()
            .unwrap()
            .contains("429 throttling backoff")
    );
}

#[test]
fn credit_funded_plan_windows_are_not_holds() {
    let now = 10_000;
    let reset = now + 7_200;
    let policy = Policy::default();
    let req = request();

    for (name, windows) in [
        (
            "claude",
            vec![percent_window(
                "claude-weekly",
                AllowanceId::Claude,
                FULL_WINDOW_BPS,
                100,
                reset,
            )],
        ),
        (
            "codex",
            vec![percent_window(
                "codex-weekly",
                AllowanceId::Codex,
                FULL_WINDOW_BPS,
                100,
                reset,
            )],
        ),
        (
            "agy",
            vec![percent_window(
                "gemini-weekly",
                AllowanceId::Gemini,
                FULL_WINDOW_BPS,
                100,
                reset,
            )],
        ),
        (
            "agy-3p",
            vec![
                percent_window("3p-weekly", AllowanceId::ThirdParty, FULL_WINDOW_BPS, 100, reset),
                percent_window("gemini-weekly", AllowanceId::Gemini, FULL_WINDOW_BPS, 100, reset),
            ],
        ),
    ] {
        // Funded credits covering the depleted plan window: not a hold.
        let mut covered = driver(windows.clone());
        covered.credit_coverage = Some(DriverCreditCoverage {
            enabled: true,
            available: true,
        });
        let decision = route(&req, &fleet_with(now, &[(name, covered.clone())]), &policy);
        let cand = candidate(&decision, name);
        assert_eq!(
            cand.band,
            CapacityBand::Open,
            "{name} should be Open when credit-covered"
        );
        assert_eq!(
            cand.rejection, None,
            "{name} should not be rejected when credit-covered"
        );
        assert!(
            cand.weight > 0,
            "{name} should have positive weight when credit-covered"
        );
        assert_eq!(cand.next_eligible_at, None, "{name} should not wait on reset");
        assert!(
            cand.reason.as_deref().is_some_and(|r| r.contains("funded credits")),
            "{name} reason: {:?}",
            cand.reason
        );

        // Disabled switch or unavailable/stale credits: depleted plan window is still a BudgetStop.
        for (enabled_flag, available_flag) in [(false, true), (true, false), (false, false)] {
            let mut uncovered = driver(windows.clone());
            uncovered.credit_coverage = Some(DriverCreditCoverage {
                enabled: enabled_flag,
                available: available_flag,
            });
            let decision = route(&req, &fleet_with(now, &[(name, uncovered)]), &policy);
            let cand = candidate(&decision, name);
            assert_eq!(
                cand.band,
                CapacityBand::Held,
                "{name} ({enabled_flag}/{available_flag})"
            );
            assert_eq!(
                cand.rejection,
                Some(Rejection::BudgetStop),
                "{name} ({enabled_flag}/{available_flag})"
            );
        }

        // Actual provider hold still wins even when credits are enabled and available.
        let mut held = covered;
        held.holds.push(Hold {
            reason: "provider refusal".into(),
            next_eligible_at: Some(reset),
        });
        let decision = route(&req, &fleet_with(now, &[(name, held)]), &policy);
        let cand = candidate(&decision, name);
        assert_eq!(cand.band, CapacityBand::Held, "{name} real hold must win");
        assert_eq!(cand.rejection, Some(Rejection::Held), "{name} real hold must win");
    }
}

#[test]
fn router_state_preserves_window_duration_and_supports_older_reports() {
    for minutes in [0, 300, 10_080, 90] {
        let window = QuotaWindow::builder()
            .id("codex:primary")
            .allowance(AllowanceId::Codex)
            .window_minutes(minutes)
            .build();
        let report = router_state(
            &fleet_with(1_000, &[("codex", driver(vec![window]))]),
            &Policy::default(),
        );
        let codex = report.drivers.iter().find(|driver| driver.driver == "codex").unwrap();
        let projected = &codex.allowances[0].windows[0];
        assert_eq!(projected.window_minutes, (minutes > 0).then_some(minutes));
        let mut wire = serde_json::to_value(projected).unwrap();
        assert_eq!(wire["window_minutes"], serde_json::json!(projected.window_minutes));
        wire.as_object_mut().unwrap().remove("window_minutes");
        let older: boss_protocol::RouteWindowState = serde_json::from_value(wire).unwrap();
        assert_eq!(older.window_minutes, None);
    }
}

#[test]
fn router_state_reports_each_drivers_credit_coverage() {
    // Distinct values so that swapped or dropped fields are caught.
    let mut covered = enabled();
    covered.credit_coverage = Some(DriverCreditCoverage {
        enabled: true,
        available: false,
    });
    let report = router_state(
        &fleet_with(1_000, &[("claude", covered), ("bedrock", enabled())]),
        &Policy::default(),
    );
    let coverage = |slug: &str| {
        report
            .drivers
            .iter()
            .find(|driver| driver.driver == slug)
            .unwrap()
            .credit_coverage
            .as_ref()
            .map(|c| (c.enabled, c.available))
    };
    assert_eq!(coverage("claude"), Some((true, false)));
    assert_eq!(coverage("bedrock"), None);
}
