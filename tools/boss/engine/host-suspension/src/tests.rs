use std::time::Duration;

use super::*;

const BASE_WALL_MS: i64 = 1_796_400_000_000;

fn make_bracket(
    host_id: &str,
    boot_id: &str,
    start_ms: i64,
    end_ms: i64,
    suspended_min_ms: u64,
    suspended_max_ms: u64,
) -> SampleBracket {
    let wall_len_ms = u64::try_from(end_ms - start_ms).unwrap_or(0);
    let suspended_mid_ms = suspended_min_ms + (suspended_max_ms - suspended_min_ms) / 2;
    let awake_ms = wall_len_ms.saturating_sub(suspended_mid_ms);
    SampleBracket::builder()
        .identity(HostIdentity::new(host_id, boot_id))
        .clock_pair(ClockPairKind::Synthetic)
        .units(ClockUnits::Nanoseconds)
        .start_wall_unix_ms(start_ms)
        .end_wall_unix_ms(end_ms)
        .continuous_delta_ns(wall_len_ms * 1_000_000)
        .awake_delta_ns(awake_ms * 1_000_000)
        .suspended_ns(suspended_mid_ms * 1_000_000)
        .suspended_min_ns(suspended_min_ms * 1_000_000)
        .suspended_max_ns(suspended_max_ms * 1_000_000)
        .read_uncertainty_ns((suspended_max_ms - suspended_min_ms) * 1_000_000)
        .build()
}

#[test]
fn awake_only_bracket_measures_zero_suspension() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    clock.advance_awake(Duration::from_secs(30));
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.continuous_delta_ms(), 30_000);
    assert_eq!(bracket.awake_delta_ms(), 30_000);
    assert_eq!(bracket.suspended_ns, 0);
    assert_eq!(bracket.suspended_min_ns, 0);
    assert_eq!(bracket.suspended_max_ns, 0);
    assert_eq!(bracket.epoch_discontinuity, None);
}

#[test]
fn mixed_awake_and_sleep_bracket_recovers_exact_suspended_quantity() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    // Simulate a restart or long tick spanning 20s awake + 5h asleep + 15s awake on the same boot.
    clock.advance_awake(Duration::from_secs(20));
    clock.advance_asleep(Duration::from_secs(5 * 3600));
    clock.advance_awake(Duration::from_secs(15));
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.awake_delta_ms(), 35_000);
    assert_eq!(bracket.suspended_ms(), 18_000_000);
    assert_eq!(bracket.continuous_delta_ms(), 18_035_000);
    assert_eq!(bracket.wall_delta_ms(), 18_035_000);
    assert_eq!(bracket.epoch_discontinuity, None);
}

#[test]
fn read_bracket_uncertainty_bounds_suspended_quantity_and_tolerates_tiny_read_skew() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    clock.set_read_uncertainty_ns(20_000); // 20 us
    let s0 = clock.sample().unwrap();
    assert_eq!(s0.continuous_min_ns(), 0);
    assert_eq!(s0.continuous_max_ns(), 10_000);
    assert_eq!(s0.suspended_since_boot_bounds_ns(), Some((0, 10_000)));

    // Advance 10s awake + 40ms sleep, with 30 us read uncertainty on second sample.
    clock.advance_awake(Duration::from_secs(10));
    clock.advance_asleep(Duration::from_millis(40));
    clock.set_read_uncertainty_ns(30_000);
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.read_uncertainty_ns, 50_000);
    assert_eq!(bracket.suspended_ns, 40_000_000);
    // dc_min = (10_040_000_000 - 15_000) - (0 + 10_000) = 10_039_975_000 -> - 10s = 39_975_000
    assert_eq!(bracket.suspended_min_ns, 39_975_000);
    // dc_max = (10_040_000_000 + 15_000) - 0 = 10_040_015_000 -> - 10s = 40_015_000
    assert_eq!(bracket.suspended_max_ns, 40_015_000);
    assert!(bracket.suspended_min_ns <= bracket.suspended_ns);
    assert!(bracket.suspended_ns <= bracket.suspended_max_ns);

    // Tiny skew where awake_ns ticks 5 us ahead of continuous midpoint (within read_uncertainty)
    // must NOT be flagged as a discontinuity.
    let s2 = HostClockSample::builder()
        .identity(HostIdentity::new(LOCAL_HOST_ID, "boot-1"))
        .clock_pair(ClockPairKind::Synthetic)
        .wall_unix_ms(BASE_WALL_MS + 1_000)
        .continuous_ns(1_000_000_000)
        .awake_ns(1_000_005_000)
        .read_uncertainty_ns(20_000)
        .build();
    let base = HostClockSample::builder()
        .identity(HostIdentity::new(LOCAL_HOST_ID, "boot-1"))
        .clock_pair(ClockPairKind::Synthetic)
        .wall_unix_ms(BASE_WALL_MS)
        .continuous_ns(0)
        .awake_ns(0)
        .read_uncertainty_ns(20_000)
        .build();
    let BracketOutcome::Measured(tiny_skew) = evaluate_bracket(&base, &s2, &BracketConfig::default()) else {
        panic!("expected tiny read skew within bracket to remain measured");
    };
    assert_eq!(tiny_skew.suspended_ns, 0);
    assert_eq!(tiny_skew.suspended_min_ns, 0);
    assert_eq!(tiny_skew.suspended_max_ns, 5_000);
}

#[test]
fn reboot_is_detected_as_boot_changed_discontinuity() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    clock.advance_awake(Duration::from_secs(600));
    let before = clock.sample().unwrap();

    clock.reboot("boot-2", Duration::from_secs(120));
    clock.advance_awake(Duration::from_secs(10));
    let after = clock.sample().unwrap();

    assert_eq!(
        evaluate_bracket(&before, &after, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::BootChanged {
            prev_boot_id: "boot-1".to_owned(),
            curr_boot_id: "boot-2".to_owned(),
        })
    );
}

#[test]
fn host_machine_and_clock_pair_mismatches_refuse_subtraction() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    clock.set_machine_id(Some("machine-a".to_owned()));
    let s0 = clock.sample().unwrap();

    clock.advance_awake(Duration::from_secs(5));
    clock.set_host_id("spoke-2");
    let host_diff = clock.sample().unwrap();
    assert_eq!(
        evaluate_bracket(&s0, &host_diff, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::HostMismatch {
            prev_host_id: LOCAL_HOST_ID.to_owned(),
            curr_host_id: "spoke-2".to_owned(),
        })
    );

    clock.set_host_id(LOCAL_HOST_ID);
    clock.set_machine_id(Some("machine-b".to_owned()));
    let machine_diff = clock.sample().unwrap();
    assert_eq!(
        evaluate_bracket(&s0, &machine_diff, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::MachineMismatch {
            prev_machine_id: "machine-a".to_owned(),
            curr_machine_id: "machine-b".to_owned(),
        })
    );

    clock.set_machine_id(Some("machine-a".to_owned()));
    clock.set_clock_pair(ClockPairKind::MacosRawPair);
    let pair_diff = clock.sample().unwrap();
    assert_eq!(
        evaluate_bracket(&s0, &pair_diff, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::ClockPairChanged {
            prev: ClockPairKind::Synthetic,
            curr: ClockPairKind::MacosRawPair,
        })
    );
}

#[test]
fn monotonic_resets_and_awake_exceeding_continuous_are_detected() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    clock.advance_awake(Duration::from_secs(100));
    let s0 = clock.sample().unwrap();

    // Continuous clock jumps backwards on the same boot.
    let mut continuous_reset = s0.clone();
    continuous_reset.continuous_ns = 50_000_000_000;
    continuous_reset.wall_unix_ms += 5_000;
    assert_eq!(
        evaluate_bracket(&s0, &continuous_reset, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::ContinuousClockReset {
            prev_ns: 100_000_000_000,
            curr_ns: 50_000_000_000,
        })
    );

    // Awake clock jumps backwards on the same boot.
    let mut awake_reset = s0.clone();
    awake_reset.continuous_ns += 5_000_000_000;
    awake_reset.awake_ns = 40_000_000_000;
    awake_reset.wall_unix_ms += 5_000;
    assert_eq!(
        evaluate_bracket(&s0, &awake_reset, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::AwakeClockReset {
            prev_ns: 100_000_000_000,
            curr_ns: 40_000_000_000,
        })
    );

    // Awake clock advances significantly faster than continuous clock.
    let mut awake_fast = s0.clone();
    awake_fast.continuous_ns += 5_000_000_000;
    awake_fast.awake_ns += 5_050_000_000; // 50 ms faster than continuous (> 1 ms tolerance)
    awake_fast.wall_unix_ms += 5_000;
    assert_eq!(
        evaluate_bracket(&s0, &awake_fast, &BracketConfig::default()),
        BracketOutcome::Discontinuity(BracketDiscontinuity::AwakeExceededContinuous {
            continuous_delta_ns: 5_000_000_000,
            awake_delta_ns: 5_050_000_000,
            read_uncertainty_ns: 0,
        })
    );
}

#[test]
fn wall_clock_steps_preserve_monotonic_suspension_and_flag_epoch_discontinuity() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();

    // 10s awake + 30s asleep, plus a -60s NTP backward wall-clock jump.
    clock.advance_awake(Duration::from_secs(10));
    clock.advance_asleep(Duration::from_secs(30));
    clock.step_wall_clock_ms(-60_000);
    let s_back = clock.sample().unwrap();

    let BracketOutcome::Measured(back_bracket) = evaluate_bracket(&s0, &s_back, &BracketConfig::default()) else {
        panic!("expected measured monotonic bracket with epoch discontinuity");
    };
    assert_eq!(back_bracket.suspended_ms(), 30_000);
    let disc = back_bracket
        .epoch_discontinuity
        .expect("backward wall step must flag epoch discontinuity");
    assert_eq!(disc.wall_delta_ms, -20_000);
    assert_eq!(disc.continuous_delta_ms, 40_000);
    assert_eq!(disc.skew_ms, -60_000);

    // Forward wall-clock jump of +5 minutes.
    let s1 = clock.sample().unwrap();
    clock.advance_awake(Duration::from_secs(5));
    clock.step_wall_clock_ms(300_000);
    let s_fwd = clock.sample().unwrap();
    let BracketOutcome::Measured(fwd_bracket) = evaluate_bracket(&s1, &s_fwd, &BracketConfig::default()) else {
        panic!("expected measured monotonic bracket with forward epoch discontinuity");
    };
    assert_eq!(fwd_bracket.suspended_ms(), 0);
    assert_eq!(
        fwd_bracket.epoch_discontinuity,
        Some(EpochDiscontinuity {
            wall_delta_ms: 305_000,
            continuous_delta_ms: 5_000,
            skew_ms: 300_000,
        })
    );
}

#[test]
fn normal_crystal_drift_over_24_hours_does_not_flag_epoch_discontinuity() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    clock.advance_asleep(Duration::from_secs(24 * 3600));
    // Simulate 50 ppm oscillator/NTP frequency drift over 24 hours (~4.32 s).
    clock.step_wall_clock_ms(4_320);
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.epoch_discontinuity, None);
    assert_eq!(bracket.suspended_ms(), 86_400_000);
}

#[test]
fn overlap_full_containment_emits_point_estimate_and_confirmed_truth() {
    let brackets = vec![
        make_bracket(LOCAL_HOST_ID, "boot-1", 10_000, 20_000, 0, 0),
        make_bracket(LOCAL_HOST_ID, "boot-1", 20_000, 80_000, 45_000, 45_000),
        make_bracket(LOCAL_HOST_ID, "boot-1", 80_000, 100_000, 0, 0),
    ];

    let overlap = bounded_suspension_overlap(LOCAL_HOST_ID, 10_000, 100_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.covered_ms, 90_000);
    assert_eq!(overlap.uncovered_ms, 0);
    assert_eq!(overlap.suspended_min_ms, 45_000);
    assert_eq!(overlap.suspended_max_ms, 45_000);
    assert_eq!(overlap.point_suspended_ms, Some(45_000));
    assert_eq!(overlap.uncertainty_ms, 0);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Confirmed);
}

#[test]
fn overlap_zero_sleep_partial_brackets_yield_exact_zero_point_and_none_truth() {
    let brackets = vec![
        make_bracket(LOCAL_HOST_ID, "boot-1", 0, 30_000, 0, 0),
        make_bracket(LOCAL_HOST_ID, "boot-1", 30_000, 60_000, 0, 0),
    ];

    // Query starts and ends strictly inside the two brackets.
    let overlap = bounded_suspension_overlap(LOCAL_HOST_ID, 10_000, 50_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.covered_ms, 40_000);
    assert_eq!(overlap.suspended_min_ms, 0);
    assert_eq!(overlap.suspended_max_ms, 0);
    assert_eq!(overlap.point_suspended_ms, Some(0));
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::None);
}

#[test]
fn overlap_partial_bracket_with_moderate_sleep_returns_bounds_without_point_estimate() {
    // 60s bracket with 30s of sleep; query overlaps only the last 20s (L_in = 20s, L_out = 40s).
    let brackets = vec![make_bracket(LOCAL_HOST_ID, "boot-1", 0, 60_000, 30_000, 30_000)];

    let overlap = bounded_suspension_overlap(LOCAL_HOST_ID, 40_000, 60_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.suspended_min_ms, 0);
    assert_eq!(overlap.suspended_max_ms, 20_000);
    assert_eq!(overlap.uncertainty_ms, 20_000);
    assert_eq!(overlap.point_suspended_ms, None);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Unknown);
}

#[test]
fn overlap_partial_bracket_with_large_sleep_proves_confirmed_overlap_via_pigeonhole() {
    // 60s bracket with 55s of sleep; query overlaps 40s (L_in = 40s, L_out = 20s).
    // At most 20s can lie outside, so at least 55 - 20 = 35s MUST lie inside.
    let brackets = vec![make_bracket(LOCAL_HOST_ID, "boot-1", 0, 60_000, 55_000, 55_000)];

    let overlap = bounded_suspension_overlap(LOCAL_HOST_ID, 20_000, 60_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.suspended_min_ms, 35_000);
    assert_eq!(overlap.suspended_max_ms, 40_000);
    assert_eq!(overlap.uncertainty_ms, 5_000);
    assert_eq!(overlap.point_suspended_ms, None);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Confirmed);

    // If L_out = 500ms <= 1000ms resolution, bounds [54_500, 55_000] coincide within resolution.
    let tight = bounded_suspension_overlap(LOCAL_HOST_ID, 500, 60_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(tight.suspended_min_ms, 54_500);
    assert_eq!(tight.suspended_max_ms, 55_000);
    assert_eq!(tight.uncertainty_ms, 500);
    assert_eq!(tight.point_suspended_ms, Some(54_750));
    assert_eq!(tight.sleep_overlap, SleepOverlapTruth::Confirmed);
}

#[test]
fn overlap_uncovered_gaps_and_remote_hosts_never_fabricate_zero_sleep() {
    let brackets = vec![
        make_bracket(LOCAL_HOST_ID, "boot-1", 10_000, 30_000, 0, 0),
        // Gap from 30_000..40_000 (e.g. across a reboot).
        make_bracket(LOCAL_HOST_ID, "boot-2", 40_000, 60_000, 0, 0),
    ];

    let partial = bounded_suspension_overlap(LOCAL_HOST_ID, 10_000, 60_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(partial.coverage, OverlapCoverage::Partial);
    assert_eq!(partial.covered_ms, 40_000);
    assert_eq!(partial.uncovered_ms, 10_000);
    assert_eq!(partial.point_suspended_ms, None);
    assert_eq!(partial.sleep_overlap, SleepOverlapTruth::Unknown);

    // Partial coverage where the covered bracket already proves positive sleep -> Confirmed, still no point value.
    let brackets_with_sleep = vec![make_bracket(LOCAL_HOST_ID, "boot-1", 10_000, 30_000, 15_000, 15_000)];
    let partial_confirmed = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        10_000,
        60_000,
        &brackets_with_sleep,
        DEFAULT_POINT_RESOLUTION_MS,
    );
    assert_eq!(partial_confirmed.coverage, OverlapCoverage::Partial);
    assert_eq!(partial_confirmed.point_suspended_ms, None);
    assert_eq!(partial_confirmed.sleep_overlap, SleepOverlapTruth::Confirmed);

    // Remote host does not inherit local brackets.
    let remote = bounded_suspension_overlap("remote-linux-1", 10_000, 30_000, &brackets, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(remote.coverage, OverlapCoverage::Uncovered);
    assert_eq!(remote.covered_ms, 0);
    assert_eq!(remote.uncovered_ms, 20_000);
    assert_eq!(remote.point_suspended_ms, None);
    assert_eq!(remote.sleep_overlap, SleepOverlapTruth::Unknown);
}

#[test]
fn overlap_epoch_discontinuity_and_overlapping_brackets_block_point_correction() {
    let mut jumped = make_bracket(LOCAL_HOST_ID, "boot-1", 10_000, 50_000, 20_000, 20_000);
    jumped.epoch_discontinuity = Some(EpochDiscontinuity {
        wall_delta_ms: 40_000,
        continuous_delta_ms: 10_000,
        skew_ms: 30_000,
    });

    let overlap = bounded_suspension_overlap(LOCAL_HOST_ID, 10_000, 50_000, &[jumped], DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(overlap.coverage, OverlapCoverage::Discontinuity);
    assert_eq!(overlap.discontinuity_count, 1);
    assert_eq!(overlap.point_suspended_ms, None);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Unknown);

    // Overlapping wall intervals in caller input must not double-subtract.
    let overlapping = vec![
        make_bracket(LOCAL_HOST_ID, "boot-1", 10_000, 30_000, 5_000, 5_000),
        make_bracket(LOCAL_HOST_ID, "boot-1", 20_000, 40_000, 5_000, 5_000),
    ];
    let overlap_dup =
        bounded_suspension_overlap(LOCAL_HOST_ID, 10_000, 40_000, &overlapping, DEFAULT_POINT_RESOLUTION_MS);
    assert_eq!(overlap_dup.coverage, OverlapCoverage::Discontinuity);
    assert_eq!(overlap_dup.discontinuity_count, 1);
    assert_eq!(overlap_dup.point_suspended_ms, None);
    assert_eq!(overlap_dup.sleep_overlap, SleepOverlapTruth::Unknown);
}

#[test]
fn overlap_handles_zero_length_and_inverted_query_windows_and_unsupported() {
    let brackets = vec![make_bracket(LOCAL_HOST_ID, "boot-1", 10_000, 20_000, 0, 0)];

    let zero_covered = bounded_suspension_overlap(LOCAL_HOST_ID, 15_000, 15_000, &brackets, 1_000);
    assert_eq!(zero_covered.coverage, OverlapCoverage::Full);
    assert_eq!(zero_covered.point_suspended_ms, Some(0));
    assert_eq!(zero_covered.sleep_overlap, SleepOverlapTruth::None);

    let zero_uncovered = bounded_suspension_overlap(LOCAL_HOST_ID, 25_000, 25_000, &brackets, 1_000);
    assert_eq!(zero_uncovered.coverage, OverlapCoverage::Uncovered);
    assert_eq!(zero_uncovered.point_suspended_ms, None);
    assert_eq!(zero_uncovered.sleep_overlap, SleepOverlapTruth::Unknown);

    let inverted = bounded_suspension_overlap(LOCAL_HOST_ID, 20_000, 10_000, &brackets, 1_000);
    assert_eq!(inverted.coverage, OverlapCoverage::Discontinuity);
    assert_eq!(inverted.point_suspended_ms, None);
    assert_eq!(inverted.sleep_overlap, SleepOverlapTruth::Unknown);

    let unsupported = SuspensionOverlap::unsupported(10_000, 20_000, 1_000);
    assert_eq!(unsupported.coverage, OverlapCoverage::Unsupported);
    assert_eq!(unsupported.uncovered_ms, 10_000);
    assert_eq!(unsupported.point_suspended_ms, None);
    assert_eq!(unsupported.sleep_overlap, SleepOverlapTruth::Unknown);
}

#[test]
fn overlap_carries_sub_threshold_backward_wall_step_into_bounds_and_uncertainty() {
    // 10s asleep with a -1,500ms wall step (below the 2,000ms discontinuity threshold).
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    clock.advance_asleep(Duration::from_secs(10));
    clock.step_wall_clock_ms(-1_500);
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.epoch_discontinuity, None);
    assert_eq!(bracket.wall_delta_ms(), 8_500);
    assert_eq!(bracket.continuous_delta_ms(), 10_000);
    assert_eq!(bracket.suspended_ms(), 10_000);
    assert_eq!(bracket.epoch_skew_ms(), -1_500);
    assert_eq!(bracket.epoch_skew_abs_ms(), 1_500);

    // Querying the full 8,500ms wall interval must NOT silently drop 1,500ms or claim 0 uncertainty.
    let overlap = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS,
        BASE_WALL_MS + 8_500,
        std::slice::from_ref(&bracket),
        DEFAULT_POINT_RESOLUTION_MS,
    );
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.covered_ms, 8_500);
    assert_eq!(overlap.suspended_min_ms, 8_500);
    assert_eq!(overlap.suspended_max_ms, 10_000);
    assert_eq!(overlap.uncertainty_ms, 1_500);
    assert_eq!(overlap.point_suspended_ms, None);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Confirmed);
}

#[test]
fn overlap_backward_wall_step_prevents_false_confirmed_on_partial_query() {
    // 100s continuous (90s asleep + 10s awake) with a -1,900ms wall step -> wall span 98.1s.
    // All 90s of sleep could lie in the first 90s of physical time (outside the last 10s wall query).
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    clock.advance_asleep(Duration::from_secs(90));
    clock.advance_awake(Duration::from_secs(10));
    clock.step_wall_clock_ms(-1_900);
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.epoch_discontinuity, None);
    assert_eq!(bracket.wall_delta_ms(), 98_100);
    assert_eq!(bracket.epoch_skew_abs_ms(), 1_900);

    // Query the last 10s of the wall span: L_in = 10,000, L_out = 88,100, K = 1,900 -> L_out + K = 90,000.
    let overlap = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS + 88_100,
        BASE_WALL_MS + 98_100,
        std::slice::from_ref(&bracket),
        DEFAULT_POINT_RESOLUTION_MS,
    );
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.suspended_min_ms, 0);
    assert_eq!(overlap.suspended_max_ms, 11_900);
    assert_eq!(overlap.uncertainty_ms, 11_900);
    assert_eq!(overlap.point_suspended_ms, None);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Unknown);
}

#[test]
fn overlap_carries_sub_threshold_forward_wall_step_and_small_step_within_resolution() {
    // 10s asleep with a +1,500ms forward wall step -> wall span 11,500ms, skew = 1,500ms.
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    clock.advance_asleep(Duration::from_secs(10));
    clock.step_wall_clock_ms(1_500);
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.epoch_discontinuity, None);
    assert_eq!(bracket.epoch_skew_ms(), 1_500);
    assert_eq!(bracket.epoch_skew_abs_ms(), 1_500);

    let overlap = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS,
        BASE_WALL_MS + 11_500,
        std::slice::from_ref(&bracket),
        DEFAULT_POINT_RESOLUTION_MS,
    );
    assert_eq!(overlap.coverage, OverlapCoverage::Full);
    assert_eq!(overlap.suspended_min_ms, 8_500);
    assert_eq!(overlap.suspended_max_ms, 10_000);
    assert_eq!(overlap.uncertainty_ms, 1_500);
    assert_eq!(overlap.point_suspended_ms, None);
    assert_eq!(overlap.sleep_overlap, SleepOverlapTruth::Confirmed);

    // Small -200ms step stays within 1,000ms resolution: emits conservative bounds AND midpoint estimate.
    let small_clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let t0 = small_clock.sample().unwrap();
    small_clock.advance_asleep(Duration::from_secs(10));
    small_clock.step_wall_clock_ms(-200);
    let t1 = small_clock.sample().unwrap();

    let BracketOutcome::Measured(small_bracket) = evaluate_bracket(&t0, &t1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    let small_overlap = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS,
        BASE_WALL_MS + 9_800,
        std::slice::from_ref(&small_bracket),
        DEFAULT_POINT_RESOLUTION_MS,
    );
    assert_eq!(small_overlap.coverage, OverlapCoverage::Full);
    assert_eq!(small_overlap.suspended_min_ms, 9_800);
    assert_eq!(small_overlap.suspended_max_ms, 10_000);
    assert_eq!(small_overlap.uncertainty_ms, 200);
    assert_eq!(small_overlap.point_suspended_ms, Some(9_900));
    assert_eq!(small_overlap.sleep_overlap, SleepOverlapTruth::Confirmed);
}

#[test]
fn overlap_carries_long_bracket_crystal_drift_into_uncertainty() {
    // 24h asleep with 50 ppm oscillator/NTP drift (+4,320ms) — tolerated by evaluate_bracket.
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let s0 = clock.sample().unwrap();
    clock.advance_asleep(Duration::from_secs(24 * 3600));
    clock.step_wall_clock_ms(4_320);
    let s1 = clock.sample().unwrap();

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    assert_eq!(bracket.epoch_discontinuity, None);
    assert_eq!(bracket.epoch_skew_abs_ms(), 4_320);

    // At 1,000ms resolution, 4,320ms drift exceeds resolution -> no point estimate.
    let tight = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS,
        BASE_WALL_MS + 86_404_320,
        std::slice::from_ref(&bracket),
        DEFAULT_POINT_RESOLUTION_MS,
    );
    assert_eq!(tight.coverage, OverlapCoverage::Full);
    assert_eq!(tight.suspended_min_ms, 86_395_680);
    assert_eq!(tight.suspended_max_ms, 86_400_000);
    assert_eq!(tight.uncertainty_ms, 4_320);
    assert_eq!(tight.point_suspended_ms, None);
    assert_eq!(tight.sleep_overlap, SleepOverlapTruth::Confirmed);

    // At 5,000ms resolution, 4,320ms uncertainty fits -> point estimate is emitted.
    let coarse = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS,
        BASE_WALL_MS + 86_404_320,
        std::slice::from_ref(&bracket),
        5_000,
    );
    assert_eq!(coarse.point_suspended_ms, Some(86_397_840));
}

#[test]
fn unsupported_host_clock_returns_unsupported_error_not_zero_sleep() {
    let clock = UnsupportedHostClock::new("windows");
    let err = clock.sample().unwrap_err();
    assert!(err.is_unsupported());
    assert_eq!(err, ClockError::UnsupportedPlatform { os: "windows" });

    let mut sampler = HostClockSampler::new(Box::new(clock), BracketConfig::default());
    assert!(sampler.poll().unwrap_err().is_unsupported());
    let diag = sampler.diagnostics();
    assert_eq!(
        diag.availability,
        SamplerAvailability::Unsupported {
            os: "windows".to_owned()
        }
    );
    assert_eq!(diag.samples_taken, 0);
    assert_eq!(diag.consecutive_errors, 1);
}

#[test]
fn sampler_recovers_after_reboot_and_transient_errors() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    let mut sampler = HostClockSampler::new(Box::new(clock.clone()), BracketConfig::default());

    assert!(matches!(sampler.poll().unwrap(), SampleStep::Initial(_)));

    clock.advance_awake(Duration::from_secs(10));
    clock.advance_asleep(Duration::from_secs(120));
    match sampler.poll().unwrap() {
        SampleStep::Transition {
            outcome: BracketOutcome::Measured(b),
            ..
        } => assert_eq!(b.suspended_ms(), 120_000),
        other => panic!("expected measured sleep transition, got {other:?}"),
    }

    // Transient error preserves previous anchor and marks degraded until recovery.
    clock.set_error(Some(ClockError::SyscallFailed {
        call: "CLOCK_MONOTONIC_RAW",
        errno: Some(libc::EIO),
        detail: "simulated io error".to_owned(),
    }));
    assert!(sampler.poll().is_err());
    assert_eq!(sampler.diagnostics().consecutive_errors, 1);
    assert!(matches!(
        sampler.diagnostics().availability,
        SamplerAvailability::Degraded { .. }
    ));

    // Recover and reboot: sampler records discontinuity and resets anchor cleanly.
    clock.set_error(None);
    clock.reboot("boot-2", Duration::from_secs(60));
    match sampler.poll().unwrap() {
        SampleStep::Transition {
            outcome: BracketOutcome::Discontinuity(BracketDiscontinuity::BootChanged { .. }),
            ..
        } => {}
        other => panic!("expected boot change discontinuity, got {other:?}"),
    }

    // Subsequent tick on new boot measures cleanly from the fresh anchor.
    clock.advance_awake(Duration::from_secs(5));
    clock.advance_asleep(Duration::from_secs(30));
    match sampler.poll().unwrap() {
        SampleStep::Transition {
            outcome: BracketOutcome::Measured(b),
            ..
        } => assert_eq!(b.suspended_ms(), 30_000),
        other => panic!("expected measured transition on new boot, got {other:?}"),
    }

    let diag = sampler.diagnostics();
    assert_eq!(diag.availability, SamplerAvailability::Supported);
    assert_eq!(diag.samples_taken, 4);
    assert_eq!(diag.brackets_measured, 2);
    assert_eq!(diag.discontinuities, 1);
    assert_eq!(diag.total_suspended_ms(), 150_000);
    assert_eq!(diag.consecutive_errors, 0);
}

#[test]
fn types_roundtrip_through_serde_json() {
    let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot-1", BASE_WALL_MS);
    clock.set_machine_id(Some("machine-uuid-1".to_owned()));
    let s0 = clock.sample().unwrap();
    clock.advance_awake(Duration::from_secs(10));
    clock.advance_asleep(Duration::from_secs(20));
    let s1 = clock.sample().unwrap();
    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("expected measured bracket");
    };
    let overlap = bounded_suspension_overlap(
        LOCAL_HOST_ID,
        BASE_WALL_MS,
        BASE_WALL_MS + 30_000,
        std::slice::from_ref(&bracket),
        DEFAULT_POINT_RESOLUTION_MS,
    );

    let s1_rt: HostClockSample = serde_json::from_str(&serde_json::to_string(&s1).unwrap()).unwrap();
    let b_rt: SampleBracket = serde_json::from_str(&serde_json::to_string(&bracket).unwrap()).unwrap();
    let o_rt: SuspensionOverlap = serde_json::from_str(&serde_json::to_string(&overlap).unwrap()).unwrap();
    assert_eq!(s1_rt, s1);
    assert_eq!(b_rt, bracket);
    assert_eq!(o_rt, overlap);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn platform_clock_produces_valid_identity_and_tight_awake_bracket() {
    let clock = platform_clock();
    let s0 = clock.sample().expect("platform clock sample 0 must succeed");
    assert_eq!(s0.identity.host_id, LOCAL_HOST_ID);
    assert!(!s0.identity.boot_id.is_empty(), "boot_id must be non-empty");
    assert!(s0.wall_unix_ms > 1_700_000_000_000, "wall_unix_ms should be plausible");
    assert!(
        s0.suspended_since_boot_bounds_ns().is_some(),
        "continuous clock must not trail awake clock beyond read bracket: {s0:?}"
    );
    #[cfg(target_os = "macos")]
    assert_eq!(s0.clock_pair, ClockPairKind::MacosRawPair);
    #[cfg(target_os = "linux")]
    assert_eq!(s0.clock_pair, ClockPairKind::LinuxBoottimePair);

    std::thread::sleep(Duration::from_millis(25));
    let s1 = clock.sample().expect("platform clock sample 1 must succeed");
    assert_eq!(s0.identity.boot_id, s1.identity.boot_id);

    let BracketOutcome::Measured(bracket) = evaluate_bracket(&s0, &s1, &BracketConfig::default()) else {
        panic!("two live awake samples must produce a measured bracket");
    };
    assert!(
        bracket.awake_delta_ms() >= 15,
        "expected >= 15ms awake elapsed, got {:?}",
        bracket
    );
    assert_eq!(bracket.epoch_discontinuity, None);
    // An awake 25ms sleep in a test must not report spurious multi-second suspension.
    assert!(
        bracket.suspended_ms() < 500,
        "unexpected suspension during awake test tick: {bracket:?}"
    );
}
