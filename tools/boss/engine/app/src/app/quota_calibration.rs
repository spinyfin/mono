//! Quota weight calibration: the stored fit, its schedule and its read.
//!
//! The fit is pure and lives in `boss_engine_quota_calibration`. This module
//! hands it the retained quota history, stores the result in the work DB's
//! metadata, refits from the quota sampler's loop once the stored fit is
//! stale, and serves the read behind `boss cost quota-weights`.
//!
//! Kiro is not fitted. Its share is credits over the plan allowance. The
//! allowance is the plan total in Kiro's own usage report, kept here each
//! time a Kiro quota probe returns one, unless the `kiro.credit_allowance`
//! setting overrides it. The pool is assembled on every request and is never
//! part of the stored fit.

use super::*;

use boss_engine_runtime::settings::{KIRO_BILLING_PERIOD_DAYS_SETTING, KIRO_CREDIT_ALLOWANCE_SETTING};
use boss_protocol::{
    DRIVER_SLUG_KIRO, DriverQuotaEntry, DriverQuotaOutcome, KiroAllowanceSource, KiroCreditPool, KiroPlanReport,
    PROVIDER_CREDIT_UNIT_KIRO, ProviderCreditTotals, QuotaCalibrationReport,
};

/// Metadata key holding the last scheduled fit as JSON.
const STORED_REPORT_KEY: &str = "quota_calibration";
/// Metadata key holding Kiro's latest plan report as JSON. The quota
/// snapshot table keeps percentages only, and the allowance is the plan
/// total behind Kiro's.
const KIRO_PLAN_KEY: &str = "kiro_plan_report";
/// The sampler refits once the stored fit is this old. Readings arrive every
/// 15 minutes and a fit needs days of them, so a few hours loses nothing.
const REFRESH_AFTER_SECONDS: i64 = 6 * 3600;
const SECONDS_PER_DAY: i64 = 86_400;

/// Serve the calibration: the stored fit, or a fresh one when `recompute` is
/// set or nothing has been stored yet. A fresh fit from a read is reported as
/// not stored and is never written; only the schedule writes.
pub(super) async fn handle_get_quota_calibration(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetQuotaCalibration { recompute } = req else {
        unreachable!()
    };
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    match read_report(&server_state, &work_db, recompute, now).await {
        Ok(report) => send_response(&sink, &request_id, FrontendEvent::QuotaCalibrationResult { report }),
        Err(err) => send_work_error(&sink, &request_id, format!("Calibrating quota weights: {err:#}")),
    }
}

async fn read_report(
    server_state: &ServerState,
    work_db: &WorkDb,
    recompute: bool,
    now: i64,
) -> anyhow::Result<QuotaCalibrationReport> {
    let stored = if recompute { None } else { load_stored(work_db) };
    let mut report = match stored {
        Some(report) => report,
        None => fit(work_db, now).await?,
    };
    report.kiro = Some(kiro_pool(server_state, work_db, now).await?);
    Ok(report)
}

/// Refit and store when the stored fit is missing, unreadable or stale.
/// Called from the quota sampler's loop, so a failure is logged and the next
/// tick tries again.
pub(super) async fn refresh_if_due(server_state: &ServerState, now: i64) {
    let work_db = &server_state.work_db;
    let fresh = load_stored(work_db)
        .and_then(|report| report.fitted_at_epoch_s)
        .is_some_and(|fitted_at| (0..REFRESH_AFTER_SECONDS).contains(&now.saturating_sub(fitted_at)));
    if fresh {
        return;
    }
    let report = match fit(work_db, now).await {
        Ok(report) => QuotaCalibrationReport { stored: true, ..report },
        Err(err) => {
            tracing::warn!(?err, "quota_calibration: scheduled fit failed");
            return;
        }
    };
    let stored = serde_json::to_string(&report)
        .map_err(anyhow::Error::from)
        .and_then(|json| work_db.set_metadata(STORED_REPORT_KEY, &json));
    if let Err(err) = stored {
        tracing::warn!(?err, "quota_calibration: storing the fit failed");
    }
}

/// Fit every series over the whole retained quota history.
async fn fit(work_db: &WorkDb, now: i64) -> anyhow::Result<QuotaCalibrationReport> {
    let since = now.saturating_sub(boss_work_db::DRIVER_QUOTA_RETENTION_DAYS.saturating_mul(SECONDS_PER_DAY));
    let history = super::engine_meta::load_quota_history(work_db, Some(since), Some(now))
        .await?
        .unwrap_or_default();
    let calibration =
        boss_work_db::db_diagnostics::spawn_blocking(move || boss_engine_quota_calibration::calibrate(&history))
            .await
            .map_err(|err| anyhow::anyhow!("quota calibration task failed: {err}"))?;
    Ok(QuotaCalibrationReport::builder()
        .fitted_at_epoch_s(now)
        .since_epoch_s(since)
        .until_epoch_s(now)
        .series(calibration.series)
        .drivers_without_readings(calibration.drivers_without_readings)
        .build())
}

/// The last scheduled fit. A value this build cannot parse (written by a
/// build with a different report shape) reads as never fitted, so the next
/// tick replaces it.
pub(crate) fn load_stored(work_db: &WorkDb) -> Option<QuotaCalibrationReport> {
    let json = match work_db.get_metadata(STORED_REPORT_KEY) {
        Ok(json) => json?,
        Err(err) => {
            tracing::warn!(?err, "quota_calibration: reading the stored fit failed");
            return None;
        }
    };
    match serde_json::from_str(&json) {
        Ok(report) => Some(report),
        Err(err) => {
            tracing::warn!(?err, "quota_calibration: stored fit is unreadable; refitting");
            None
        }
    }
}

/// Keep the plan figures of a Kiro quota reading. Called for every stored
/// probe outcome; anything but a Kiro reading that carries a plan total
/// leaves the last kept report in place, so a failed probe never erases it.
pub(super) fn remember_kiro_plan(work_db: &WorkDb, entry: &DriverQuotaEntry) {
    let Some(report) = kiro_plan_report(entry) else {
        return;
    };
    let stored = serde_json::to_string(&report)
        .map_err(anyhow::Error::from)
        .and_then(|json| work_db.set_metadata(KIRO_PLAN_KEY, &json));
    if let Err(err) = stored {
        tracing::warn!(?err, "quota_calibration: storing the Kiro plan report failed");
    }
}

fn kiro_plan_report(entry: &DriverQuotaEntry) -> Option<KiroPlanReport> {
    if entry.driver != DRIVER_SLUG_KIRO {
        return None;
    }
    let DriverQuotaOutcome::Reading(reading) = &entry.outcome else {
        return None;
    };
    reading.windows.iter().find_map(|limit| {
        let allowance = limit.limit_amount.filter(|total| usable_allowance(*total))?;
        Some(KiroPlanReport {
            observed_at_epoch_s: entry.observed_at_epoch_s,
            allowance_credits: allowance,
            used_credits: limit.used_amount.filter(|used| used.is_finite()),
            used_percent: limit.used_percent,
            resets_on: limit.resets_at_text.clone(),
        })
    })
}

fn usable_allowance(credits: f64) -> bool {
    credits.is_finite() && credits > 0.0
}

/// The last kept Kiro plan report. An unreadable value reads as none kept;
/// the next Kiro reading replaces it.
fn load_kiro_plan(work_db: &WorkDb) -> Option<KiroPlanReport> {
    let json = match work_db.get_metadata(KIRO_PLAN_KEY) {
        Ok(json) => json?,
        Err(err) => {
            tracing::warn!(?err, "quota_calibration: reading the Kiro plan report failed");
            return None;
        }
    };
    match serde_json::from_str::<KiroPlanReport>(&json) {
        Ok(report) => Some(report).filter(|report| usable_allowance(report.allowance_credits)),
        Err(err) => {
            tracing::warn!(?err, "quota_calibration: stored Kiro plan report is unreadable");
            None
        }
    }
}

pub(crate) async fn kiro_pool(
    server_state: &ServerState,
    work_db: &WorkDb,
    now: i64,
) -> anyhow::Result<KiroCreditPool> {
    let settings = &server_state.settings;
    let allowance = settings.get_int(KIRO_CREDIT_ALLOWANCE_SETTING).unwrap_or(0);
    let plan = load_kiro_plan(work_db);
    let days = settings.get_int(KIRO_BILLING_PERIOD_DAYS_SETTING).unwrap_or(30).max(1);
    let since = now.saturating_sub(days.saturating_mul(SECONDS_PER_DAY));
    let reader = work_db.reader()?;
    let (totals, unmeasured_runs) = boss_work_db::db_diagnostics::spawn_blocking(move || -> anyhow::Result<_> {
        let mut records = reader.cost_records_for_window(since, now)?;
        reader.resolve_cost_record_drivers(&mut records);
        // Kiro runs that recorded no credits at all (failed capture, an older
        // run, one not yet reported) are counted before they are dropped, so
        // the share can say it is missing their usage.
        let unmeasured = records
            .iter()
            .filter(|record| record.driver.as_deref() == Some(DRIVER_SLUG_KIRO) && record.provider_credits.is_none())
            .count();
        records.retain(|record| record.provider_credits.is_some());
        let report = boss_engine_runtime::cost_report::build_window_cost_report(since, now, &records, false, now);
        let totals = report
            .overall
            .provider_credits
            .into_iter()
            .find(|totals| totals.unit == PROVIDER_CREDIT_UNIT_KIRO);
        Ok((totals, unmeasured))
    })
    .await
    .map_err(|err| anyhow::anyhow!("kiro credit load task failed: {err}"))??;
    Ok(kiro_pool_from(
        allowance,
        plan,
        days,
        since..now,
        totals.as_ref(),
        unmeasured_runs,
    ))
}

/// Resolve only the plan allowance; no cost history or aggregation is needed.
pub(crate) fn kiro_allowance(server_state: &ServerState, work_db: &WorkDb) -> boss_protocol::KiroAllowance {
    resolve_kiro_allowance(
        server_state
            .settings
            .get_int(KIRO_CREDIT_ALLOWANCE_SETTING)
            .unwrap_or(0),
        load_kiro_plan(work_db).as_ref(),
    )
}

fn resolve_kiro_allowance(allowance_setting: i64, plan: Option<&KiroPlanReport>) -> boss_protocol::KiroAllowance {
    let allowance = if allowance_setting > 0 {
        Some((allowance_setting as f64, KiroAllowanceSource::Setting))
    } else {
        plan.map(|plan| (plan.allowance_credits, KiroAllowanceSource::ProviderReport))
    };
    boss_protocol::KiroAllowance::builder()
        .maybe_allowance_credits(allowance.map(|(credits, _)| credits))
        .maybe_allowance_source(allowance.map(|(_, source)| source))
        .build()
}

/// Credits over allowance, with no fitted weight and no conversion to tokens.
/// A set `kiro.credit_allowance` wins over the plan total Kiro reported.
/// Only the main portion counts toward the share: it is the portion Kiro's
/// own session total reports. `unmeasured_runs` counts Kiro runs in the
/// window that recorded no credits; any of them makes the total and share a
/// lower bound.
fn kiro_pool_from(
    allowance_setting: i64,
    plan: Option<KiroPlanReport>,
    billing_period_days: i64,
    window: std::ops::Range<i64>,
    totals: Option<&ProviderCreditTotals>,
    unmeasured_runs: usize,
) -> KiroCreditPool {
    let allowance = resolve_kiro_allowance(allowance_setting, plan.as_ref());
    let main = totals.and_then(|totals| totals.main);
    let percent = allowance
        .allowance_credits
        .zip(main)
        .map(|(credits, main)| main / credits * 100.0);
    KiroCreditPool::builder()
        .maybe_allowance_credits(allowance.allowance_credits)
        .maybe_allowance_source(allowance.allowance_source)
        .maybe_plan(plan)
        .billing_period_days(billing_period_days)
        .since_epoch_s(window.start)
        .until_epoch_s(window.end)
        .runs_with_credits(totals.map_or(0, |totals| totals.runs_with_credits))
        .maybe_main_credits(main)
        .main_credits_partial(unmeasured_runs > 0 || totals.is_some_and(ProviderCreditTotals::main_partial))
        .maybe_auxiliary_credits(totals.and_then(|totals| totals.auxiliary))
        .maybe_delegated_credits(totals.and_then(|totals| totals.delegated))
        .maybe_percent_of_allowance(percent)
        .build()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;
    use boss_protocol::{
        DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow,
        QuotaCalibrationStatus,
    };
    use boss_work_db::WorkDbTestCreators;

    const NOW: i64 = 1_800_000_000;

    fn reading(driver: &str, at: i64, percent: f64) -> DriverQuotaEntry {
        DriverQuotaEntry {
            driver: driver.to_owned(),
            observed_at_epoch_s: at,
            outcome: DriverQuotaOutcome::Reading(
                DriverQuotaReading::builder()
                    .used_percent(percent)
                    .window(DriverQuotaWindow::Weekly)
                    .resets_at_epoch_s(NOW + 7 * SECONDS_PER_DAY)
                    .source("test")
                    .build(),
            ),
        }
    }

    /// Two claude readings an hour apart and one failed codex probe.
    fn seed(state: &ServerState) {
        let db = &state.work_db;
        db.driver_quota_insert(&reading("claude", NOW - 7_200, 10.0)).unwrap();
        db.driver_quota_insert(&reading("claude", NOW - 3_600, 11.0)).unwrap();
        db.driver_quota_insert(&DriverQuotaEntry {
            driver: "codex".to_owned(),
            observed_at_epoch_s: NOW - 3_600,
            outcome: DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::NotAuthenticated,
                reason: "session expired for account 1234".to_owned(),
            },
        })
        .unwrap();
    }

    fn stored_json(state: &ServerState) -> Option<String> {
        state.work_db.get_metadata(STORED_REPORT_KEY).unwrap()
    }

    #[tokio::test]
    async fn a_read_before_any_scheduled_fit_fits_without_storing() {
        let (state, _dir) = test_server_state();
        seed(&state);

        let report = read_report(&state, &state.work_db, false, NOW).await.unwrap();

        assert!(!report.stored);
        assert_eq!(report.fitted_at_epoch_s, Some(NOW));
        assert_eq!(
            report.since_epoch_s,
            Some(NOW - boss_work_db::DRIVER_QUOTA_RETENTION_DAYS * SECONDS_PER_DAY)
        );
        assert_eq!(report.until_epoch_s, Some(NOW));
        let [series] = report.series.as_slice() else {
            panic!("expected one series, got {:?}", report.series);
        };
        assert_eq!(series.driver, "claude");
        assert_eq!(series.status, QuotaCalibrationStatus::NotCalibrated);
        assert_eq!(series.intervals.total, 1);
        assert!(
            series
                .weights
                .iter()
                .all(|weight| weight.points_per_million_tokens.is_none())
        );
        assert!(!series.reasons.is_empty(), "a refusal always says why");
        // Every probed driver without a series is named, not omitted.
        let gaps: Vec<&str> = report
            .drivers_without_readings
            .iter()
            .map(|gap| gap.driver.as_str())
            .collect();
        assert_eq!(gaps, ["agy", "agy-3p", "codex", "grok"]);
        let gap = &report.drivers_without_readings[2];
        assert!(gap.detail.contains("not_authenticated"), "{}", gap.detail);
        assert!(
            !gap.detail.contains("1234"),
            "the provider's own failure text stays out of the report: {}",
            gap.detail
        );
        assert_eq!(stored_json(&state), None, "a read never writes the fit");
    }

    #[tokio::test]
    async fn the_schedule_stores_a_fit_and_refits_only_once_it_is_stale() {
        let (state, _dir) = test_server_state();
        seed(&state);

        refresh_if_due(&state, NOW).await;
        let first = read_report(&state, &state.work_db, false, NOW + 60).await.unwrap();
        assert!(first.stored);
        assert_eq!(first.fitted_at_epoch_s, Some(NOW));
        assert_eq!(first.series.len(), 1);

        // The stored copy holds the fit only; Kiro is read on each request.
        let stored: QuotaCalibrationReport = serde_json::from_str(&stored_json(&state).unwrap()).unwrap();
        assert_eq!(stored.kiro, None);
        assert!(first.kiro.is_some());

        refresh_if_due(&state, NOW + REFRESH_AFTER_SECONDS - 1).await;
        let still = read_report(&state, &state.work_db, false, NOW + REFRESH_AFTER_SECONDS)
            .await
            .unwrap();
        assert_eq!(still.fitted_at_epoch_s, Some(NOW), "a fresh fit is kept");

        refresh_if_due(&state, NOW + REFRESH_AFTER_SECONDS).await;
        let refit = read_report(&state, &state.work_db, false, NOW + REFRESH_AFTER_SECONDS)
            .await
            .unwrap();
        assert_eq!(refit.fitted_at_epoch_s, Some(NOW + REFRESH_AFTER_SECONDS));
        assert!(refit.stored);
    }

    #[tokio::test]
    async fn recompute_ignores_the_stored_fit_and_leaves_it_in_place() {
        let (state, _dir) = test_server_state();
        seed(&state);
        refresh_if_due(&state, NOW).await;
        let before = stored_json(&state);

        let report = read_report(&state, &state.work_db, true, NOW + 900).await.unwrap();

        assert!(!report.stored);
        assert_eq!(report.fitted_at_epoch_s, Some(NOW + 900));
        assert_eq!(stored_json(&state), before);
    }

    #[tokio::test]
    async fn an_unreadable_or_future_dated_stored_fit_is_replaced() {
        let (state, _dir) = test_server_state();
        seed(&state);
        state.work_db.set_metadata(STORED_REPORT_KEY, "{not json").unwrap();

        let report = read_report(&state, &state.work_db, false, NOW).await.unwrap();
        assert!(!report.stored, "an unreadable stored fit reads as never fitted");

        refresh_if_due(&state, NOW).await;
        let stored = read_report(&state, &state.work_db, false, NOW).await.unwrap();
        assert!(stored.stored);
        assert_eq!(stored.fitted_at_epoch_s, Some(NOW));

        // A fit dated after the clock (the clock was set back) is not fresh.
        refresh_if_due(&state, NOW - 3_600).await;
        let earlier = read_report(&state, &state.work_db, false, NOW).await.unwrap();
        assert_eq!(earlier.fitted_at_epoch_s, Some(NOW - 3_600));
    }

    #[tokio::test]
    async fn the_handler_replies_with_the_report_and_an_unknown_kiro_allowance() {
        let (state, _dir) = test_server_state();
        let sink = make_session_sink();
        handle_get_quota_calibration(
            Dispatch::builder()
                .server_state(state.clone())
                .work_db(state.work_db.clone())
                .sink(sink.clone())
                .session_id("session-quota-weights")
                .request_id("req-quota-weights")
                .recv_instant(std::time::Instant::now())
                .decode_ms(0.0)
                .build(),
            FrontendRequest::GetQuotaCalibration { recompute: false },
        )
        .await;
        sink.close();
        let envelope = sink.next().await.expect("the handler sends a reply");
        assert_eq!(envelope.request_id.as_deref(), Some("req-quota-weights"));
        let FrontendEvent::QuotaCalibrationResult { report } = envelope.payload else {
            panic!("expected QuotaCalibrationResult, got {:?}", envelope.payload);
        };
        assert!(report.series.is_empty());
        let kiro = report.kiro.expect("the Kiro pool is always reported");
        assert_eq!(kiro.allowance_credits, None, "no setting and no Kiro report yet");
        assert_eq!(kiro.allowance_source, None);
        assert_eq!(kiro.plan, None);
        assert_eq!(kiro.billing_period_days, 30);
        assert_eq!(kiro.until_epoch_s - kiro.since_epoch_s, 30 * SECONDS_PER_DAY);
        assert_eq!(kiro.percent_of_allowance, None);
    }

    fn totals(runs: u32, main: Option<f64>, runs_with_main: u32) -> ProviderCreditTotals {
        ProviderCreditTotals::builder()
            .unit(PROVIDER_CREDIT_UNIT_KIRO)
            .runs_with_credits(runs)
            .maybe_main(main)
            .runs_with_main(runs_with_main)
            .auxiliary(4.0)
            .runs_with_auxiliary(1)
            .build()
    }

    #[test]
    fn kiro_share_is_main_credits_over_the_allowance() {
        let pool = kiro_pool_from(2_000, None, 30, 100..200, Some(&totals(3, Some(150.0), 3)), 0);

        assert_eq!(pool.allowance_credits, Some(2_000.0));
        assert_eq!(pool.allowance_source, Some(KiroAllowanceSource::Setting));
        assert_eq!(pool.percent_of_allowance, Some(7.5));
        assert_eq!(pool.main_credits, Some(150.0));
        assert!(!pool.main_credits_partial);
        assert_eq!(pool.runs_with_credits, 3);
        // Reported beside the share, never folded into it.
        assert_eq!(pool.auxiliary_credits, Some(4.0));
        assert_eq!(pool.delegated_credits, None);
        assert_eq!((pool.since_epoch_s, pool.until_epoch_s), (100, 200));
    }

    #[test]
    fn kiro_share_is_withheld_until_the_allowance_is_known_and_credits_exist() {
        let unknown = kiro_pool_from(0, None, 30, 100..200, Some(&totals(3, Some(150.0), 2)), 0);
        assert_eq!(unknown.allowance_credits, None);
        assert_eq!(unknown.allowance_source, None);
        assert_eq!(unknown.percent_of_allowance, None);
        assert_eq!(unknown.main_credits, Some(150.0), "credits are still reported");
        assert!(unknown.main_credits_partial, "one run recorded no main portion");

        let no_runs = kiro_pool_from(2_000, None, 30, 100..200, None, 0);
        assert_eq!(no_runs.allowance_credits, Some(2_000.0));
        assert_eq!(no_runs.runs_with_credits, 0);
        assert_eq!(
            no_runs.percent_of_allowance, None,
            "no recorded credits is unknown, not 0%"
        );

        let no_main = kiro_pool_from(2_000, None, 30, 100..200, Some(&totals(1, None, 0)), 0);
        assert_eq!(no_main.percent_of_allowance, None);
    }

    fn plan(allowance: f64) -> KiroPlanReport {
        KiroPlanReport {
            observed_at_epoch_s: NOW - 900,
            allowance_credits: allowance,
            used_credits: Some(20.07),
            used_percent: 0.2,
            resets_on: Some("2027-01-01".to_owned()),
        }
    }

    #[test]
    fn allowance_resolution_needs_no_usage_aggregation() {
        let provider = plan(9_326.0);
        for setting in [-1, 0, 2_000] {
            for plan in [None, Some(provider.clone())] {
                let allowance = resolve_kiro_allowance(setting, plan.as_ref());
                let pool = kiro_pool_from(setting, plan, 30, 100..200, None, 0);
                assert_eq!(allowance.allowance_credits, pool.allowance_credits);
                assert_eq!(allowance.allowance_source, pool.allowance_source);
            }
        }
        assert_eq!(resolve_kiro_allowance(0, None).allowance_credits, None);
        assert_eq!(
            resolve_kiro_allowance(0, Some(&provider)).allowance_credits,
            Some(9_326.0)
        );
        assert_eq!(
            resolve_kiro_allowance(2_000, Some(&provider)).allowance_source,
            Some(KiroAllowanceSource::Setting)
        );
    }

    #[test]
    fn kiro_allowance_is_the_plan_total_kiro_reported_unless_the_setting_overrides_it() {
        let reported = kiro_pool_from(
            0,
            Some(plan(9_326.0)),
            30,
            100..200,
            Some(&totals(3, Some(93.26), 3)),
            0,
        );
        assert_eq!(reported.allowance_credits, Some(9_326.0));
        assert_eq!(reported.allowance_source, Some(KiroAllowanceSource::ProviderReport));
        assert_eq!(reported.percent_of_allowance, Some(1.0));
        assert_eq!(reported.plan, Some(plan(9_326.0)));

        let overridden = kiro_pool_from(
            2_000,
            Some(plan(9_326.0)),
            30,
            100..200,
            Some(&totals(3, Some(150.0), 3)),
            0,
        );
        assert_eq!(overridden.allowance_credits, Some(2_000.0));
        assert_eq!(overridden.allowance_source, Some(KiroAllowanceSource::Setting));
        assert_eq!(overridden.percent_of_allowance, Some(7.5));
        assert_eq!(
            overridden.plan,
            Some(plan(9_326.0)),
            "Kiro's own report stays visible beside the override"
        );
    }

    /// The shape of a signed-in `kiro-cli` usage report, as the probe's
    /// parser tests capture it.
    const KIRO_USAGE: &str =
        "Estimated Usage | resets on 2027-01-01 | KIRO POWER\nCredits (20.07 of 9326 covered in plan), 0.2%\n";

    fn kiro_entry(at: i64, outcome: DriverQuotaOutcome) -> DriverQuotaEntry {
        DriverQuotaEntry {
            driver: DRIVER_SLUG_KIRO.to_owned(),
            observed_at_epoch_s: at,
            outcome,
        }
    }

    #[tokio::test]
    async fn a_stored_kiro_reading_supplies_the_allowance_and_a_failed_probe_keeps_it() {
        use boss_engine_driver_quota::QuotaSnapshotSink as _;
        let (state, _dir) = test_server_state();
        let sink = super::super::engine_meta::WorkDbQuotaSink {
            db: state.work_db.clone(),
            state: Arc::downgrade(&state),
        };

        // Another driver's reading and a failed Kiro probe carry no plan.
        sink.persist(&reading("claude", NOW - 3_600, 10.0));
        sink.persist(&kiro_entry(
            NOW - 2_700,
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::NotAuthenticated,
                reason: "not signed in".to_owned(),
            },
        ));
        let before = read_report(&state, &state.work_db, false, NOW).await.unwrap();
        assert_eq!(before.kiro.as_ref().and_then(|kiro| kiro.plan.as_ref()), None);

        sink.persist(&kiro_entry(
            NOW - 1_800,
            boss_engine_driver_quota::kiro::parse_usage(KIRO_USAGE),
        ));
        sink.persist(&kiro_entry(
            NOW - 900,
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: "timed out".to_owned(),
            },
        ));

        let report = read_report(&state, &state.work_db, false, NOW).await.unwrap();
        let kiro = report.kiro.expect("the Kiro pool is always reported");
        assert_eq!(kiro.allowance_credits, Some(9_326.0));
        assert_eq!(kiro.allowance_source, Some(KiroAllowanceSource::ProviderReport));
        assert_eq!(
            kiro.plan,
            Some(KiroPlanReport {
                observed_at_epoch_s: NOW - 1_800,
                allowance_credits: 9_326.0,
                used_credits: Some(20.07),
                used_percent: 0.2,
                resets_on: Some("2027-01-01".to_owned()),
            })
        );
        assert_eq!(kiro.percent_of_allowance, None, "no engine run recorded credits");
        // Kiro is a credit pool: it is neither fitted nor listed as a gap.
        assert!(report.series.iter().all(|series| series.driver != DRIVER_SLUG_KIRO));
        assert!(
            report
                .drivers_without_readings
                .iter()
                .all(|gap| gap.driver != DRIVER_SLUG_KIRO)
        );
    }

    #[tokio::test]
    async fn an_unreadable_kept_kiro_plan_reads_as_none() {
        let (state, _dir) = test_server_state();
        state.work_db.set_metadata(KIRO_PLAN_KEY, "{not json").unwrap();
        assert_eq!(load_kiro_plan(&state.work_db), None);

        let zero = serde_json::to_string(&plan(0.0)).unwrap();
        state.work_db.set_metadata(KIRO_PLAN_KEY, &zero).unwrap();
        assert_eq!(load_kiro_plan(&state.work_db), None, "a zero allowance divides nothing");
    }

    /// Two Kiro runs in the window, one with recorded credits and one with
    /// none: the share is a lower bound and says so.
    #[tokio::test]
    async fn a_kiro_run_without_credits_makes_the_share_a_lower_bound() {
        use boss_engine_storage_values::provider_credits::{
            ProviderCreditAmount, ProviderCreditPortion, ProviderCreditRecord, ProviderCreditSource, ProviderCreditUnit,
        };
        let (state, _dir) = test_server_state();
        let db = &state.work_db;
        let product = db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("kiro-credits")
                    .build(),
            )
            .unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs() + 60;

        let mut executions = Vec::new();
        for name in ["measured", "unmeasured"] {
            let task = db
                .create_chore(
                    boss_protocol::CreateChoreInput::builder()
                        .product_id(product.id.clone())
                        .name(name)
                        .repo_remote_url("https://github.com/org/repo.git")
                        .build(),
                )
                .unwrap();
            let execution = db
                .request_execution(
                    boss_protocol::RequestExecutionInput::builder()
                        .work_item_id(task.id.clone())
                        .build(),
                )
                .unwrap();
            db.record_execution_launch_config(&execution.id, DRIVER_SLUG_KIRO, "auto", None)
                .unwrap();
            db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
                .unwrap();
            executions.push(execution.id);
        }
        db.record_provider_credits(
            &executions[0],
            &ProviderCreditRecord {
                unit: ProviderCreditUnit::KiroCredit,
                session_id: "session-1".into(),
                turn_id: None,
                cli_version: None,
                amounts: vec![ProviderCreditAmount {
                    portion: ProviderCreditPortion::Main,
                    amount: 100.0,
                    source: ProviderCreditSource::SessionUsage,
                }],
            },
        )
        .unwrap();

        let kiro = read_report(&state, &state.work_db, false, now)
            .await
            .unwrap()
            .kiro
            .expect("the Kiro pool is always reported");
        assert_eq!(kiro.main_credits, Some(100.0));
        assert_eq!(kiro.runs_with_credits, 1);
        assert!(
            kiro.main_credits_partial,
            "a run with no credits is missing from the total"
        );
    }
}
