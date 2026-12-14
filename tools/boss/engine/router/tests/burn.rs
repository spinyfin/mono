use boss_engine_router::*;

fn policy() -> CapacityParams {
    CapacityParams::uncalibrated()
}

fn interval() -> BurnInterval {
    BurnInterval::builder()
        .allowance(AllowanceId::Gemini)
        .window_id("gemini-weekly")
        .start_epoch_s(1_000)
        .end_epoch_s(4_600)
        .start_used_bps(1_000)
        .end_used_bps(1_300)
        .native_worker_seconds(3_600)
        .build()
}

#[test]
fn whole_percent_steps_are_ignored_until_several_points_move() {
    let mut small = interval();
    small.end_used_bps = 1_100;
    assert_eq!(
        estimate_burn(&[small], AllowanceId::Gemini, "gemini-weekly", &policy()).bps_per_worker_hour,
        None
    );
    let estimate = estimate_burn(&[interval()], AllowanceId::Gemini, "gemini-weekly", &policy());
    assert_eq!(estimate.bps_per_worker_hour, Some(300));
}

#[test]
fn downward_readings_and_reset_crossings_never_count_as_negative_burn() {
    let mut down = interval();
    down.end_used_bps = 800;
    let mut reset = interval();
    reset.crossed_reset = true;
    reset.end_used_bps = 4_000;
    assert_eq!(
        estimate_burn(&[down, reset], AllowanceId::Gemini, "gemini-weekly", &policy()).bps_per_worker_hour,
        None
    );
}

#[test]
fn kiro_credit_deltas_ignore_billing_period_crossings() {
    let same = BurnInterval::builder()
        .allowance(AllowanceId::KiroPlan)
        .window_id("plan-credits")
        .start_epoch_s(1_000)
        .end_epoch_s(4_600)
        .start_used_bps(200)
        .end_used_bps(200)
        .start_credits_milli(20_000)
        .end_credits_milli(56_000)
        .native_worker_seconds(3_600)
        .build();
    let mut crossed = same.clone();
    crossed.crossed_billing_period = true;
    crossed.end_credits_milli = Some(1_000);
    let policy = policy();
    assert_eq!(
        estimate_burn(
            std::slice::from_ref(&same),
            AllowanceId::KiroPlan,
            "plan-credits",
            &policy
        )
        .credit_milli_per_worker_hour,
        Some(36_000)
    );
    assert_eq!(
        estimate_burn(
            std::slice::from_ref(&crossed),
            AllowanceId::KiroPlan,
            "plan-credits",
            &policy
        )
        .credit_milli_per_worker_hour,
        None
    );
}

#[test]
fn auxiliary_gemini_hours_are_charged_until_measured() {
    let mut interval = interval();
    interval.native_worker_seconds = 0;
    interval.auxiliary_worker_seconds = 3_600;
    let mut policy = policy();
    assert_eq!(
        estimate_burn(
            std::slice::from_ref(&interval),
            AllowanceId::Gemini,
            "gemini-weekly",
            &policy
        )
        .bps_per_worker_hour,
        Some(300)
    );
    policy.auxiliary_gemini_unmeasured = false;
    assert_eq!(
        estimate_burn(
            std::slice::from_ref(&interval),
            AllowanceId::Gemini,
            "gemini-weekly",
            &policy
        )
        .bps_per_worker_hour,
        None
    );
}

#[test]
fn missing_and_short_intervals_never_imply_unlimited_capacity() {
    let mut short = interval();
    short.native_worker_seconds = 10;
    let empty = estimate_burn(&[], AllowanceId::Gemini, "gemini-weekly", &policy());
    assert_eq!(empty.bps_per_worker_hour, None);
    assert_eq!(empty.credit_milli_per_worker_hour, None);
    assert_eq!(
        estimate_burn(&[short], AllowanceId::Gemini, "gemini-weekly", &policy()).bps_per_worker_hour,
        None
    );
    assert_eq!(prior_burn_bps_for_window(PRIOR_FIVE_HOUR_BURN_BPS, 0), None);
    assert!(prior_burn_bps_for_window(PRIOR_FIVE_HOUR_BURN_BPS, 300).is_some());
}

#[test]
fn mixed_gemini_interval_does_not_dilute_native_burn() {
    let native_only = interval();
    let mut mixed = interval();
    mixed.auxiliary_worker_seconds = 9 * 3_600;
    let policy = policy();
    let native_est = estimate_burn(&[native_only], AllowanceId::Gemini, "gemini-weekly", &policy);
    let mixed_est = estimate_burn(&[mixed], AllowanceId::Gemini, "gemini-weekly", &policy);
    assert_eq!(native_est.bps_per_worker_hour, Some(300));
    assert_eq!(
        mixed_est.bps_per_worker_hour,
        Some(300),
        "auxiliary hours must not dilute native Gemini burn"
    );
}

#[test]
fn consecutive_small_and_flat_intervals_accumulate_without_upward_bias() {
    let steps = [(1_000, 1_000), (1_000, 1_100), (1_100, 1_200), (1_200, 1_300)];
    let intervals: Vec<BurnInterval> = steps
        .iter()
        .enumerate()
        .map(|(idx, &(start_bps, end_bps))| {
            let start_s = 1_000 + (idx as i64) * 900;
            BurnInterval::builder()
                .allowance(AllowanceId::Claude)
                .window_id("claude-5h")
                .start_epoch_s(start_s)
                .end_epoch_s(start_s + 900)
                .start_used_bps(start_bps)
                .end_used_bps(end_bps)
                .native_worker_seconds(900)
                .build()
        })
        .collect();
    let est = estimate_burn(&intervals, AllowanceId::Claude, "claude-5h", &policy());
    assert_eq!(est.bps_per_worker_hour, Some(300));
}

#[test]
fn kiro_credit_burn_is_not_capped_by_percentage_limit() {
    let high_credit_burn = BurnInterval::builder()
        .allowance(AllowanceId::KiroPlan)
        .window_id("plan-credits")
        .start_epoch_s(1_000)
        .end_epoch_s(4_600)
        .start_used_bps(0)
        .end_used_bps(2_500)
        .start_credits_milli(0)
        .end_credits_milli(2_500_000)
        .native_worker_seconds(3_600)
        .build();
    let est = estimate_burn(&[high_credit_burn], AllowanceId::KiroPlan, "plan-credits", &policy());
    assert_eq!(est.credit_milli_per_worker_hour, Some(2_500_000));
}
