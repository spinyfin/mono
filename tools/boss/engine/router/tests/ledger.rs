use boss_engine_router::*;

fn baseline() -> QuotaWindow {
    QuotaWindow::builder()
        .id("claude-5h")
        .allowance(AllowanceId::Claude)
        .used_bps(5_000)
        .observed_at_epoch_s(1_000)
        .resets_at_epoch_s(10_000)
        .status(SampleStatus::Fresh)
        .build()
}

#[test]
fn unchanged_usage_with_reset_jitter_or_missing_metadata_does_not_renew() {
    let params = CapacityParams::uncalibrated();
    let base = baseline();
    let consumed = BoundedAdmissionLedger::default().consume(AllowanceId::Claude, &[&base], 1_000);
    for reset in [Some(10_001), Some(9_999), None] {
        let mut probe = base.clone();
        probe.observed_at_epoch_s += params.admission_observe_secs;
        probe.resets_at_epoch_s = reset;
        let observed = consumed.observe(AllowanceId::Claude, &[&probe], &params);
        assert!(!observed.available(AllowanceId::Claude, 0), "reset={reset:?}");
        // Losing a reset must not prevent a subsequent real rollover.
        probe.observed_at_epoch_s = 10_000;
        probe.resets_at_epoch_s = Some(28_000);
        probe.used_bps = 0;
        assert!(
            observed
                .observe(AllowanceId::Claude, &[&probe], &params)
                .available(AllowanceId::Claude, 0)
        );
    }
}

#[test]
fn appearing_reset_seeds_rollover_detection_without_lowering_usage() {
    let params = CapacityParams::uncalibrated();
    for date_only in [false, true] {
        let mut base = baseline();
        base.resets_at_epoch_s = None;
        let consumed = BoundedAdmissionLedger::default().consume(AllowanceId::Claude, &[&base], 1_000);
        let mut probe = base.clone();
        probe.observed_at_epoch_s += params.admission_observe_secs;
        if date_only {
            probe.resets_at_date = Some("2027-01-01".into());
        } else {
            probe.resets_at_epoch_s = Some(10_000);
        }
        let seeded = consumed.observe(AllowanceId::Claude, &[&probe], &params);
        assert!(!seeded.available(AllowanceId::Claude, 0));
        probe.used_bps = 4_000;
        let dipped = consumed.observe(AllowanceId::Claude, &[&probe], &params);
        probe.used_bps = 5_000;
        assert!(
            !dipped
                .observe(AllowanceId::Claude, &[&probe], &params)
                .available(AllowanceId::Claude, 0)
        );
        probe.used_bps = 0;
        probe.observed_at_epoch_s = 10_000;
        if date_only {
            probe.resets_at_date = Some("2027-02-01".into());
        } else {
            probe.resets_at_epoch_s = Some(28_000);
        }
        assert!(
            seeded
                .observe(AllowanceId::Claude, &[&probe], &params)
                .available(AllowanceId::Claude, 0)
        );
    }
}

#[test]
fn dropped_or_earlier_reset_date_does_not_renew() {
    let params = CapacityParams::uncalibrated();
    let mut base = baseline();
    base.resets_at_epoch_s = None;
    base.resets_at_date = Some("2027-02-01".into());
    let consumed = BoundedAdmissionLedger::default().consume(AllowanceId::Claude, &[&base], 1_000);
    for date in [None, Some("2027-01-01")] {
        let mut probe = base.clone();
        probe.observed_at_epoch_s += params.admission_observe_secs;
        probe.resets_at_date = date.map(str::to_owned);
        assert!(
            !consumed
                .observe(AllowanceId::Claude, &[&probe], &params)
                .available(AllowanceId::Claude, 0)
        );
    }
}

#[test]
fn dropping_credits_on_a_dip_cannot_renew_on_percentage_rebound() {
    let params = CapacityParams::uncalibrated();
    let mut base = baseline();
    base.credits_used_milli = Some(50_000);
    let consumed = BoundedAdmissionLedger::default().consume(AllowanceId::Claude, &[&base], 1_000);
    let mut probe = base.clone();
    probe.observed_at_epoch_s += params.admission_observe_secs;
    probe.credits_used_milli = None;
    probe.used_bps = 4_000;
    let rebased = consumed.observe(AllowanceId::Claude, &[&probe], &params);
    assert!(!rebased.available(AllowanceId::Claude, 0));
    probe.used_bps = 4_500;
    assert!(
        !rebased
            .observe(AllowanceId::Claude, &[&probe], &params)
            .available(AllowanceId::Claude, 0)
    );
    probe.used_bps = 5_001;
    assert!(
        rebased
            .observe(AllowanceId::Claude, &[&probe], &params)
            .available(AllowanceId::Claude, 0)
    );
}
