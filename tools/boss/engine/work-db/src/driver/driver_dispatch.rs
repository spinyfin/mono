//! Per-driver dispatch hold as allocation sees it, for the Settings quota card.
//!
//! The engine is the only authority on whether a driver is held, why, and until
//! when. This projection reuses [`super::driver_exhaustion::driver_availability`]
//! plus the same credit freshness rules dispatch uses, so the card cannot
//! disagree with the gate.

use crate::*;
use boss_protocol::{DRIVER_QUOTA_ORDER, DriverDispatchState, DriverDispatchStatus};

pub(crate) fn driver_dispatch_statuses(conn: &Connection, now: i64) -> Result<Vec<DriverDispatchStatus>> {
    let availability = super::driver_exhaustion::driver_availability(conn)?;
    driver_dispatch_statuses_with_availability(conn, now, &availability)
}

/// Build the dispatch projection from an availability snapshot the caller
/// already computed. The availability refresh uses this so the Bedrock spend
/// read is not repeated for the routing snapshot and the dispatch projection.
pub(crate) fn driver_dispatch_statuses_with_availability(
    conn: &Connection,
    now: i64,
    availability: &DriverAvailability,
) -> Result<Vec<DriverDispatchStatus>> {
    let raw = super::driver_exhaustion::load_exhaustion(conn)?;
    let refusals = crate::driver_cli_admission::refusals(conn)?;
    let mut statuses: Vec<_> = DRIVER_QUOTA_ORDER
        .iter()
        .map(|driver| classify(conn, driver, now, availability, &raw, &refusals))
        .collect::<Result<_>>()?;
    // Bedrock and OpenRouter have no subscription quota, so they get a status
    // only while something holds them. The OpenRouter weekly limit is not one
    // of those: the app reads it from the budget status.
    let budget_held = availability.bedrock_budget.as_ref().is_some_and(|budget| budget.held);
    for (driver, budget_held) in [
        (boss_protocol::DRIVER_SLUG_BEDROCK, budget_held),
        (boss_protocol::DRIVER_SLUG_OPENROUTER, false),
    ] {
        if budget_held
            || availability.blocked.iter().any(|block| block.driver == driver)
            || refusals.contains_key(driver)
        {
            statuses.push(classify(conn, driver, now, availability, &raw, &refusals)?);
        }
    }
    Ok(statuses)
}

fn classify(
    conn: &Connection,
    driver: &str,
    now: i64,
    availability: &DriverAvailability,
    raw: &std::collections::BTreeMap<String, DriverExhaustion>,
    refusals: &std::collections::BTreeMap<String, String>,
) -> Result<DriverDispatchStatus> {
    let block = availability.blocked.iter().find(|block| block.driver == driver);
    let pacing = availability.pacing.iter().find(|status| status.driver == driver);
    let credits_fresh = credits_fresh(conn, driver, now)?;
    let observed_usable = observed_usable(conn, driver)?;
    let flag_on = coverage_enabled(conn, driver)?;
    let raw_entry = raw.get(driver);
    let message = raw_entry
        .map(DriverExhaustion::effective_refusal_message)
        .unwrap_or_else(|| block.map(|b| b.provider_message.as_str()).unwrap_or(""));

    if let Some(block) = block {
        if block.credentials || boss_engine_driver::provider_limit::is_auth_refusal_text(&block.provider_message) {
            return Ok(credentials_status(driver));
        }
        if boss_engine_driver::provider_limit::is_credit_refusal_text(message) {
            return Ok(status(
                driver,
                DriverDispatchState::BillingLimit,
                "A billing or spending-limit failure holds dispatch. Credits cannot cover this refusal.",
                until_if_reported(block),
            ));
        }
        if raw_entry.is_some_and(|entry| entry.refusal_on_credits) {
            return Ok(status(
                driver,
                DriverDispatchState::ProviderRefusal,
                "The provider refused a request. New work waits for that hold to clear even if credits are reported.",
                until_if_reported(block),
            ));
        }
        if flag_on && observed_usable && !credits_fresh {
            return Ok(status(
                driver,
                DriverDispatchState::WaitingForFreshCredits,
                "Waiting for a fresh credit check. The last credit reading is too old to rely on.",
                None,
            ));
        }
        return Ok(status(
            driver,
            DriverDispatchState::QuotaHeld,
            quota_held_explanation(driver, block),
            until_if_reported(block),
        ));
    }

    if let Some(reason) = refusals.get(driver) {
        if boss_engine_driver::provider_limit::is_auth_refusal_text(reason) {
            return Ok(credentials_status(driver));
        }
        return Ok(status(
            driver,
            DriverDispatchState::CliAdmission,
            format!("CLI admission refused: {reason}"),
            None,
        ));
    }

    if driver == boss_protocol::DRIVER_SLUG_BEDROCK
        && let Some(budget) = availability.bedrock_budget.as_ref()
        && budget.held
    {
        let until = (budget.state == boss_protocol::BedrockBudgetState::LimitReached && budget.limit_usd != Some(0))
            .then_some(budget.resets_at_epoch_s);
        return Ok(status(
            driver,
            DriverDispatchState::BillingLimit,
            budget
                .reason
                .clone()
                .unwrap_or_else(|| "Bedrock monthly dollar limit is holding new launches.".to_owned()),
            until,
        ));
    }

    if pacing.and_then(|status| status.cap) == Some(0) {
        return Ok(status(
            driver,
            DriverDispatchState::PacingHeld,
            "Paused: the short-window allowance has no capacity for new work. New work waits until that window resumes or goes to other eligible drivers.",
            pacing.and_then(|status| status.resume_at_epoch_s),
        ));
    }

    if credits_fresh && raw_entry.is_some_and(|entry| entry.until_epoch_s > now) {
        return Ok(status(
            driver,
            DriverDispatchState::RunningOnCredits,
            running_on_credits_explanation(driver),
            None,
        ));
    }

    if pacing.and_then(|status| status.cap).is_some() {
        let cap = pacing.and_then(|status| status.cap).unwrap_or(0);
        return Ok(status(
            driver,
            DriverDispatchState::Paced,
            format!(
                "Up to {cap} workers can run at once. Additional work waits for capacity or goes to other eligible drivers."
            ),
            None,
        ));
    }

    Ok(status(
        driver,
        DriverDispatchState::Available,
        "No worker cap is currently applied. Provider limits and routing rules still apply.",
        None,
    ))
}

fn status(
    driver: &str,
    state: DriverDispatchState,
    explanation: impl Into<String>,
    until_epoch_s: Option<i64>,
) -> DriverDispatchStatus {
    DriverDispatchStatus::builder()
        .driver(driver)
        .explanation(explanation)
        .state(state)
        .maybe_until_epoch_s(until_epoch_s)
        .build()
}

fn credentials_status(driver: &str) -> DriverDispatchStatus {
    let explanation = if driver == boss_protocol::DRIVER_SLUG_OPENROUTER {
        "API key missing; add it in Settings."
    } else {
        "Sign in on the host. Authentication is checked automatically."
    };
    status(driver, DriverDispatchState::Credentials, explanation, None)
}

fn until_if_reported(block: &ActiveDriverBlock) -> Option<i64> {
    block.reset_reported.then_some(block.until_epoch_s)
}

fn quota_held_explanation(driver: &str, block: &ActiveDriverBlock) -> String {
    let name = match driver {
        "agy" => "Antigravity",
        "agy-3p" => "Antigravity (Claude)",
        "claude" => "Claude",
        "codex" => "Codex",
        boss_protocol::DRIVER_SLUG_BEDROCK => "Bedrock",
        boss_protocol::DRIVER_SLUG_OPENROUTER => "OpenRouter",
        other => other,
    };
    if block.provider_message.trim().is_empty() {
        format!(
            "Paused: the current allowance has no capacity for new work. New {name} work waits until capacity returns or goes to other eligible drivers."
        )
    } else {
        format!(
            "Paused: {}. New {name} work waits until capacity returns or goes to other eligible drivers.",
            block.provider_message.trim()
        )
    }
}

fn running_on_credits_explanation(driver: &str) -> String {
    match driver {
        "claude" => "Running on usage credits; plan quota does not pause dispatch.".to_owned(),
        "codex" => "Running on ChatGPT credits; plan quota does not pause dispatch.".to_owned(),
        _ => "Running on AI credits; subscription exhaustion does not hold dispatch.".to_owned(),
    }
}

fn credits_fresh(conn: &Connection, driver: &str, now: i64) -> Result<bool> {
    if super::agy_credits::is_agy(driver) {
        return Ok(super::agy_credits::available(conn, now)?
            .get(driver)
            .copied()
            .unwrap_or(false));
    }
    super::driver_exhaustion::credits::available(conn, driver, now)
}

fn observed_usable(conn: &Connection, driver: &str) -> Result<bool> {
    if super::agy_credits::is_agy(driver) {
        return super::agy_credits::observed_usable(conn, driver);
    }
    super::driver_exhaustion::credits::observed_usable(conn, driver)
}

fn coverage_enabled(conn: &Connection, driver: &str) -> Result<bool> {
    if super::agy_credits::is_agy(driver) {
        return super::agy_credits::credit_aware(conn);
    }
    super::driver_exhaustion::credits::coverage_enabled(conn, driver)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The same per-driver hold projection allocation uses, for the quota card.
    pub fn driver_dispatch_statuses(&self) -> Result<Vec<DriverDispatchStatus>> {
        let conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        driver_dispatch_statuses(&conn, now)
    }

    /// The same projection as [`Self::driver_dispatch_statuses`], reusing the
    /// caller's availability snapshot instead of reading Bedrock spend again.
    pub fn driver_dispatch_statuses_with_availability(
        &self,
        availability: &DriverAvailability,
    ) -> Result<Vec<DriverDispatchStatus>> {
        let conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        driver_dispatch_statuses_with_availability(&conn, now, availability)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_driver::{ProviderLimitKind, ProviderLimitSignal};
    use boss_protocol::{
        ClaudeUsageCredits, CodexCredits, DriverCreditState, DriverDispatchState, DriverQuotaEntry, DriverQuotaLimit,
        DriverQuotaOutcome, DriverQuotaReading, DriverQuotaSnapshot, DriverQuotaWindow,
    };

    const DRIVERS: [&str; 4] = ["agy", "agy-3p", "claude", "codex"];

    fn clock() -> i64 {
        boss_engine_utils::epoch_time::now_epoch_secs()
    }

    fn weekly_limit(used: f64, reset: i64) -> DriverQuotaLimit {
        DriverQuotaLimit::builder()
            .id("weekly")
            .label("weekly")
            .applies_to_dispatch(true)
            .used_percent(used)
            .window(DriverQuotaWindow::Weekly)
            .resets_at_epoch_s(reset)
            .source("fixture")
            .build()
    }

    fn five_hour_limit(used: f64, reset: i64) -> DriverQuotaLimit {
        DriverQuotaLimit::builder()
            .id("5h")
            .label("5h")
            .applies_to_dispatch(true)
            .used_percent(used)
            .window(DriverQuotaWindow::from_minutes(300))
            .resets_at_epoch_s(reset)
            .source("fixture")
            .build()
    }

    fn credits(driver: &str, payable: bool, remaining: u64) -> DriverCreditState {
        match driver {
            "claude" => DriverCreditState {
                enabled: Some(true),
                remaining_credits: Some(remaining),
                claude: Some(ClaudeUsageCredits {
                    remaining_usd_cents: Some(if payable { 221_005 } else { 0 }),
                    payable: Some(payable),
                }),
                codex: None,
            },
            "codex" => DriverCreditState {
                enabled: None,
                remaining_credits: Some(remaining),
                claude: None,
                codex: Some(CodexCredits {
                    unlimited: false,
                    payable,
                }),
            },
            _ => DriverCreditState {
                enabled: Some(true),
                remaining_credits: Some(if payable { remaining } else { 0 }),
                claude: None,
                codex: None,
            },
        }
    }

    fn snapshot(
        driver: &str,
        observed: i64,
        weekly_used: f64,
        five_hour_used: Option<f64>,
        credit: Option<DriverCreditState>,
    ) -> DriverQuotaSnapshot {
        let reset = observed + 4 * 86_400;
        let mut windows = vec![weekly_limit(weekly_used, reset)];
        if let Some(used) = five_hour_used {
            windows.push(five_hour_limit(used, observed + 3_600));
        }
        let mut reading = DriverQuotaReading::from_windows(windows, 0);
        reading.credits = credit;
        DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: driver.into(),
                observed_at_epoch_s: observed,
                outcome: DriverQuotaOutcome::Reading(reading),
            }],
            generated_at_epoch_s: Some(observed),
            ..Default::default()
        }
    }

    fn status_for(db: &WorkDb, driver: &str) -> DriverDispatchStatus {
        db.driver_dispatch_statuses()
            .unwrap()
            .into_iter()
            .find(|status| status.driver == driver)
            .unwrap_or_else(|| panic!("missing dispatch for {driver}"))
    }

    fn weekly_refusal(now: i64) -> ProviderLimitSignal {
        ProviderLimitSignal {
            kind: ProviderLimitKind::QuotaExhausted,
            provider_message: "You've hit your weekly limit · resets in four days".into(),
            reset_epoch_s: Some(now + 4 * 86_400),
            retry_after_secs: None,
        }
    }

    fn assert_matches_availability(db: &WorkDb, driver: &str, status: &DriverDispatchStatus) {
        let conn = db.connect().unwrap();
        let admitted = crate::available_drivers_with_model(&conn, &[driver], None, None)
            .map(|set| set.available.contains(&driver))
            .unwrap_or(false);
        assert_eq!(
            status.state.holds_dispatch(),
            !admitted,
            "{driver} hold {:?} admitted={admitted}",
            status.state
        );
    }

    #[test]
    fn exhausted_weekly_dispatch_matches_hold_for_each_credit_case() {
        for driver in DRIVERS {
            let payable = credits(driver, true, 11_257);

            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(&snapshot(driver, now, 100.0, None, Some(payable)), now)
                .unwrap();
            let fresh = status_for(&db, driver);
            assert_eq!(fresh.state, DriverDispatchState::RunningOnCredits, "{driver} fresh");
            assert!(!fresh.state.holds_dispatch());
            assert!(fresh.explanation.to_ascii_lowercase().contains("credit"));
            assert_matches_availability(&db, driver, &fresh);

            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            let stale_at = now - 2_000;
            db.record_quota_snapshot(&snapshot(driver, stale_at, 100.0, None, Some(payable)), stale_at)
                .unwrap();
            let stale = status_for(&db, driver);
            assert_eq!(
                stale.state,
                DriverDispatchState::WaitingForFreshCredits,
                "{driver} stale"
            );
            assert!(stale.state.holds_dispatch());
            assert!(
                stale.until_epoch_s.is_none(),
                "{driver} stale must not advertise the subscription reset"
            );
            assert!(
                stale.explanation.to_ascii_lowercase().contains("fresh"),
                "{driver}: {}",
                stale.explanation
            );
            assert_matches_availability(&db, driver, &stale);

            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(
                &snapshot(driver, now, 100.0, None, Some(credits(driver, false, 0))),
                now,
            )
            .unwrap();
            let empty = status_for(&db, driver);
            assert_eq!(empty.state, DriverDispatchState::QuotaHeld, "{driver} no credits");
            assert!(empty.state.holds_dispatch());
            assert_eq!(empty.until_epoch_s, Some(now + 4 * 86_400));
            assert_matches_availability(&db, driver, &empty);

            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(&snapshot(driver, now, 100.0, None, Some(payable)), now)
                .unwrap();
            db.check_provider_before_launch("credit-run", driver).unwrap();
            db.record_driver_exhaustion(driver, "credit-run", &weekly_refusal(now), now)
                .unwrap();
            let refused = status_for(&db, driver);
            assert_eq!(
                refused.state,
                DriverDispatchState::ProviderRefusal,
                "{driver} provider refusal"
            );
            assert!(refused.state.holds_dispatch());
            assert!(
                refused.explanation.to_ascii_lowercase().contains("refused"),
                "{driver}: {}",
                refused.explanation
            );
            assert_matches_availability(&db, driver, &refused);
        }
    }

    #[test]
    fn short_window_ceiling_is_pacing_held_when_weekly_has_headroom() {
        for driver in DRIVERS {
            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(&snapshot(driver, now, 40.0, Some(96.0), None), now)
                .unwrap();
            let status = status_for(&db, driver);
            assert_eq!(status.state, DriverDispatchState::PacingHeld, "{driver}");
            assert!(status.state.holds_dispatch());
            assert!(status.until_epoch_s.is_some(), "{driver} resume instant");
            assert_matches_availability(&db, driver, &status);
        }
    }

    #[test]
    fn exhausted_weekly_with_payable_credits_still_enforces_manual_cap() {
        for driver in DRIVERS {
            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(
                &snapshot(driver, now, 100.0, None, Some(credits(driver, true, 11_257))),
                now,
            )
            .unwrap();
            db.set_driver_pacing_override(driver, boss_protocol::DriverPacingOverride::Cap { max_workers: 2 })
                .unwrap();
            let status = status_for(&db, driver);
            assert_eq!(status.state, DriverDispatchState::RunningOnCredits, "{driver}");
            assert!(!status.state.holds_dispatch());
            let pacing = db
                .driver_pacing_snapshot(now)
                .unwrap()
                .into_iter()
                .find(|pacing| pacing.driver == driver)
                .unwrap_or_else(|| panic!("missing pacing for {driver}"));
            assert_eq!(pacing.cap, Some(2), "{driver}");
            assert_eq!(
                pacing.override_mode,
                boss_protocol::DriverPacingOverride::Cap { max_workers: 2 },
                "{driver}"
            );
            assert_matches_availability(&db, driver, &status);
        }
    }

    #[test]
    fn cli_admission_refusal_holds_funded_plan_and_clears_on_flag_off_or_recovery() {
        for driver in DRIVERS {
            let payable = credits(driver, true, 11_257);

            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(&snapshot(driver, now, 100.0, None, Some(payable)), now)
                .unwrap();
            db.record_driver_cli_admission(driver, Some("login required")).unwrap();
            let auth = status_for(&db, driver);
            assert_eq!(auth.state, DriverDispatchState::Credentials, "{driver} auth");
            assert!(auth.state.holds_dispatch());
            assert_matches_availability(&db, driver, &auth);

            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(&snapshot(driver, now, 100.0, None, Some(payable)), now)
                .unwrap();
            db.record_driver_cli_admission(driver, Some("observed CLI 2; only CLI 1 admitted"))
                .unwrap();
            let refused = status_for(&db, driver);
            assert_eq!(refused.state, DriverDispatchState::CliAdmission, "{driver} version");
            assert!(refused.state.holds_dispatch());
            assert!(
                refused.explanation.contains("CLI 2"),
                "{driver}: {}",
                refused.explanation
            );
            assert_matches_availability(&db, driver, &refused);

            db.set_driver_cli_admission_enabled(false).unwrap();
            let flag_off = status_for(&db, driver);
            assert_eq!(
                flag_off.state,
                DriverDispatchState::RunningOnCredits,
                "{driver} flag-off"
            );
            assert!(!flag_off.state.holds_dispatch());
            assert_matches_availability(&db, driver, &flag_off);

            db.set_driver_cli_admission_enabled(true).unwrap();
            db.record_driver_cli_admission(driver, None).unwrap();
            let recovered = status_for(&db, driver);
            assert_eq!(
                recovered.state,
                DriverDispatchState::RunningOnCredits,
                "{driver} recovery"
            );
            assert!(!recovered.state.holds_dispatch());
            assert_matches_availability(&db, driver, &recovered);
        }
    }

    #[test]
    fn exhausted_weekly_with_short_window_ceiling_stays_quota_held() {
        for driver in DRIVERS {
            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(&snapshot(driver, now, 100.0, Some(96.0), None), now)
                .unwrap();
            let status = status_for(&db, driver);
            assert_eq!(status.state, DriverDispatchState::QuotaHeld, "{driver}");
            assert_eq!(status.until_epoch_s, Some(now + 4 * 86_400));
            assert_matches_availability(&db, driver, &status);
        }
    }

    #[test]
    fn flag_off_with_usable_credits_is_quota_held_not_waiting_for_fresh() {
        for driver in DRIVERS {
            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(
                &snapshot(driver, now, 100.0, None, Some(credits(driver, true, 11_257))),
                now,
            )
            .unwrap();
            match driver {
                "claude" => db.set_claude_credit_aware(false).unwrap(),
                "codex" => db.set_codex_credit_aware(false).unwrap(),
                _ => db.set_agy_credit_aware(false).unwrap(),
            }
            let status = status_for(&db, driver);
            assert_eq!(status.state, DriverDispatchState::QuotaHeld, "{driver}");
            assert!(!status.explanation.to_ascii_lowercase().contains("fresh"));
            assert_matches_availability(&db, driver, &status);
        }
    }

    /// A driver inside its dollar limit but without credentials must not read
    /// as healthy: Bedrock and OpenRouter have no other status to show it.
    #[test]
    fn missing_credentials_hold_bedrock_and_openrouter_without_a_budget_hold() {
        for driver in [
            boss_protocol::DRIVER_SLUG_BEDROCK,
            boss_protocol::DRIVER_SLUG_OPENROUTER,
        ] {
            let (_dir, db) = crate::test_support::open_db();
            assert!(
                db.driver_dispatch_statuses()
                    .unwrap()
                    .iter()
                    .all(|status| status.driver != driver),
                "{driver} reports nothing while nothing holds it"
            );
            db.record_driver_credential_failure(&boss_engine_driver::DriverCredentialsUnavailable {
                driver: driver.into(),
                reason: "no credentials".into(),
            })
            .unwrap();
            let status = status_for(&db, driver);
            assert_eq!(status.state, DriverDispatchState::Credentials, "{driver}");
            assert!(status.state.holds_dispatch());
        }
    }

    #[test]
    fn billing_refusal_on_credits_is_billing_limit() {
        for driver in DRIVERS {
            let (_dir, db) = crate::test_support::open_db();
            let now = clock();
            db.record_quota_snapshot(
                &snapshot(driver, now, 100.0, None, Some(credits(driver, true, 11_257))),
                now,
            )
            .unwrap();
            db.check_provider_before_launch("bill-run", driver).unwrap();
            db.record_driver_exhaustion(
                driver,
                "bill-run",
                &ProviderLimitSignal {
                    kind: ProviderLimitKind::QuotaExhausted,
                    provider_message: "payment required".into(),
                    reset_epoch_s: Some(now + 3_600),
                    retry_after_secs: None,
                },
                now,
            )
            .unwrap();
            let status = status_for(&db, driver);
            assert_eq!(status.state, DriverDispatchState::BillingLimit, "{driver}");
            assert!(status.state.holds_dispatch());
            assert_matches_availability(&db, driver, &status);
        }
    }
}
