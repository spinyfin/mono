//! A fresh credit observation can cover plan holds, including refusals before credits became usable.
//! Keep raw plan holds intact so flag rollback and stale observations are immediate.
use super::*;
use boss_protocol::{DriverCreditState, DriverQuotaEntry, DriverQuotaOutcome};

/// A driver whose credits can cover its plan quota. Each has its own stored
/// observation and runtime-flag mirror, so one switch never affects another.
pub(super) struct Provider {
    driver: &'static str,
    observation_key: &'static str,
    flag_key: &'static str,
    usable: fn(DriverCreditState) -> bool,
    running_reason: &'static str,
}

const CLAUDE: Provider = Provider {
    driver: "claude",
    observation_key: "claude_credit_observation",
    flag_key: "claude_credit_aware",
    usable: DriverCreditState::claude_available,
    running_reason: "Running on usage credits; plan quota does not pause dispatch.",
};
const CODEX: Provider = Provider {
    driver: "codex",
    observation_key: "codex_credit_observation",
    flag_key: "codex_credit_aware",
    usable: DriverCreditState::codex_available,
    running_reason: "Running on ChatGPT credits; plan quota does not pause dispatch.",
};
const PROVIDERS: [Provider; 2] = [CLAUDE, CODEX];

pub(super) fn provider(driver: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.driver == driver)
}

pub(super) fn record(conn: &Connection, entry: &DriverQuotaEntry, now: i64) -> Result<bool> {
    let Some(provider) = provider(&entry.driver) else {
        return Ok(false);
    };
    let credit = match &entry.outcome {
        DriverQuotaOutcome::Reading(reading) => reading.credits,
        DriverQuotaOutcome::Unavailable { .. } => None,
    };
    let value = serde_json::to_string(&(entry.observed_at_epoch_s, credit))?;
    let was_available = available(conn, provider.driver, now)?;
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![provider.observation_key, value],
    )?;
    super::credit_refusals::record_usable(conn, provider.driver, now)?;
    Ok(was_available != available(conn, provider.driver, now)?)
}

pub(crate) fn coverage_enabled(conn: &Connection, driver: &str) -> Result<bool> {
    let Some(provider) = provider(driver) else {
        return Ok(false);
    };
    flag_enabled(conn, provider)
}

fn flag_enabled(conn: &Connection, provider: &Provider) -> Result<bool> {
    let flag: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [provider.flag_key], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(flag.as_deref() != Some("false"))
}

/// Whether `driver` has fresh usable credits and its switch is on. Drivers
/// without credit coverage are never available.
pub(crate) fn available(conn: &Connection, driver: &str, now: i64) -> Result<bool> {
    let Some(provider) = provider(driver) else {
        return Ok(false);
    };
    if !flag_enabled(conn, provider)? {
        return Ok(false);
    }
    let Some((observed, credit)) = observation(conn, provider)? else {
        return Ok(false);
    };
    Ok(observed <= now
        && now.saturating_sub(observed) <= CLAUDE_CREDIT_FRESH_SECS
        && credit.is_some_and(provider.usable))
}

fn observation(conn: &Connection, provider: &Provider) -> Result<Option<(i64, Option<DriverCreditState>)>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [provider.observation_key],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

pub(crate) fn observed_usable(conn: &Connection, driver: &str) -> Result<bool> {
    let Some(provider) = provider(driver) else {
        return Ok(false);
    };
    Ok(observation(conn, provider)?.is_some_and(|(_, credit)| credit.is_some_and(provider.usable)))
}

/// Drivers whose plan quota is currently covered by credits.
pub(crate) fn covered_drivers(conn: &Connection, now: i64) -> Result<Vec<&'static str>> {
    let mut covered = Vec::new();
    for provider in &PROVIDERS {
        if available(conn, provider.driver, now)? {
            covered.push(provider.driver);
        }
    }
    Ok(covered)
}

pub(super) fn project_refusal_coverage(
    conn: &Connection,
    driver: &str,
    entry: &mut DriverExhaustion,
    now: i64,
) -> Result<()> {
    if provider(driver).is_some() {
        entry.credits_available = available(conn, driver, now)?
            && super::credit_refusals::enabled(conn)?
            && !boss_engine_driver::provider_limit::is_credit_refusal_text(entry.effective_refusal_message());
    }
    Ok(())
}

pub(crate) fn project(conn: &Connection, entries: &mut BTreeMap<String, DriverExhaustion>) -> Result<()> {
    project_at(conn, entries, boss_engine_utils::epoch_time::now_epoch_secs())
}

pub(crate) fn project_at(conn: &Connection, entries: &mut BTreeMap<String, DriverExhaustion>, now: i64) -> Result<()> {
    for driver in covered_drivers(conn, now)? {
        let Some(entry) = entries.get_mut(driver) else {
            continue;
        };
        // Use the same pre-credit/refused-on-credits distinction as Antigravity.
        // Explicit billing failures cannot be paid by a stale positive balance.
        project_refusal_coverage(conn, driver, entry, now)?;
        if let Some(until) = entry.active_refusal_until() {
            // Project only the runtime refusal; retain the raw plan for rollback.
            entry.until_epoch_s = until;
            entry.reset_reported = entry.refusal_reset_is_reported();
            entry.probe_execution_id = entry.effective_refusal_probe().map(str::to_owned);
            entry.provider_message = entry.effective_refusal_message().to_owned();
            if until <= now && entry.reset_reported {
                entries.remove(driver);
            }
        } else {
            entries.remove(driver);
        }
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Runtime flag mirror; recompute waiting work from the preserved raw plan.
    pub fn set_claude_credit_aware(&self, enabled: bool) -> Result<()> {
        self.set_usage_credit_flag(CLAUDE.flag_key, enabled)
    }

    /// The Codex counterpart of [`Self::set_claude_credit_aware`].
    pub fn set_codex_credit_aware(&self, enabled: bool) -> Result<()> {
        self.set_usage_credit_flag(CODEX.flag_key, enabled)
    }

    /// Restore legacy refusal holds immediately without discarding raw evidence.
    pub fn set_usage_credit_refusal_recovery(&self, enabled: bool) -> Result<()> {
        self.set_usage_credit_flag(super::credit_refusals::FLAG, enabled)
    }

    fn set_usage_credit_flag(&self, flag_key: &str, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![flag_key, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::driver_pacing::refresh_quota_and_pacing_waiters(&tx, &mut pending)?;
        crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        tx.commit()?;
        for event in pending.into_events() {
            self.event_bus().publish(event);
        }
        Ok(())
    }

    /// Annotate presentation copies only. Stored provider windows stay unchanged.
    pub fn annotate_usage_credit_capacity(&self, snapshot: &mut boss_protocol::DriverQuotaSnapshot) -> Result<()> {
        let conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        // With the Codex switch off, clients see the quota-only reading.
        if !flag_enabled(&conn, &CODEX)? {
            for entry in &mut snapshot.entries {
                if entry.driver == CODEX.driver
                    && let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome
                {
                    reading.credits = None;
                }
            }
        }
        let covered = covered_drivers(&conn, now)?;
        if covered.is_empty() {
            return Ok(());
        }
        let entries = super::effective_exhaustion(&conn)?;
        for entry in &mut snapshot.entries {
            let Some(provider) = provider(&entry.driver) else {
                continue;
            };
            if covered.contains(&provider.driver)
                && super::driver_blocking_until(&entries, provider.driver, None, now).is_none()
                && entry.observed_at_epoch_s <= now
                && now.saturating_sub(entry.observed_at_epoch_s) <= CLAUDE_CREDIT_FRESH_SECS
                && let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome
                && reading.credits.is_some_and(provider.usable)
                && reading
                    .windows
                    .iter()
                    .any(|w| w.applies_to_dispatch && w.exhausted_at(now))
            {
                reading.display_only_reason = Some(provider.running_reason.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        ClaudeUsageCredits, CodexCredits, DriverQuotaLimit, DriverQuotaReading, DriverQuotaSnapshot, DriverQuotaWindow,
    };

    pub(super) fn snapshot(
        now: i64,
        enabled: Option<bool>,
        remaining: Option<u64>,
        payable: Option<bool>,
    ) -> DriverQuotaSnapshot {
        let mut reading = DriverQuotaReading::from_windows(
            vec![
                DriverQuotaLimit::builder()
                    .id("Current session")
                    .label("Current session")
                    .applies_to_dispatch(true)
                    .used_percent(100.0)
                    .window(DriverQuotaWindow::from_minutes(300))
                    .resets_at_epoch_s(now + 7200)
                    .source("claude -p /usage")
                    .build(),
            ],
            0,
        );
        reading.credits = Some(DriverCreditState {
            codex: None,
            enabled,
            remaining_credits: None,
            claude: Some(ClaudeUsageCredits {
                remaining_usd_cents: remaining,
                payable,
            }),
        });
        DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: now,
                outcome: DriverQuotaOutcome::Reading(reading),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn credits_cover_plan_and_pacing_but_rollback_restores_both_immediately() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let snapshot = snapshot(now, Some(true), Some(221005), Some(true));
        db.record_quota_snapshot(&snapshot, now).unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .all(|b| b.driver != "claude")
        );
        assert!(super::super::available_drivers(&db.connect().unwrap(), &["claude"], None).is_ok());
        assert!(
            db.driver_pacing_snapshot(now)
                .unwrap()
                .iter()
                .find(|p| p.driver == "claude")
                .unwrap()
                .cap
                .is_none()
        );
        db.set_claude_credit_aware(false).unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .any(|b| b.driver == "claude")
        );
        assert!(super::super::available_drivers(&db.connect().unwrap(), &["claude"], None).is_err());
        assert_eq!(
            db.driver_pacing_snapshot(now)
                .unwrap()
                .iter()
                .find(|p| p.driver == "claude")
                .unwrap()
                .cap,
            Some(0)
        );
        db.set_claude_credit_aware(true).unwrap();
        assert!(super::super::available_drivers_for_review_pool(&db.connect().unwrap(), &["claude"], None).is_ok());
        // Raw plan evidence is never deleted by a presentation or routing read.
        assert!(db.list_driver_exhaustion().unwrap().contains_key("claude"));
        assert!(!available(&db.connect().unwrap(), "claude", now + CLAUDE_CREDIT_FRESH_SECS + 1).unwrap());
    }

    #[test]
    fn failed_and_stale_observations_reinstate_preserved_plan_holds() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now - 10, Some(true), Some(221005), Some(true)), now)
            .unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .all(|b| b.driver != "claude")
        );
        let stale = snapshot(now - CLAUDE_CREDIT_FRESH_SECS - 1, Some(true), Some(221005), Some(true));
        record(&db.connect().unwrap(), &stale.entries[0], now).unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .any(|b| b.driver == "claude")
        );
        let fresh = snapshot(now - 5, Some(true), Some(221005), Some(true));
        db.record_quota_snapshot(&fresh, now).unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .all(|b| b.driver != "claude")
        );
        let failed = DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: "claude".into(),
                observed_at_epoch_s: now,
                outcome: DriverQuotaOutcome::Unavailable {
                    kind: boss_protocol::DriverQuotaFailureKind::Timeout,
                    reason: "probe timed out".into(),
                },
            }],
            ..Default::default()
        };
        db.record_quota_snapshot(&failed, now).unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .any(|b| b.driver == "claude")
        );
    }

    #[test]
    fn no_credit_capacity_preserves_the_plan_hold() {
        for (enabled, remaining, payable) in [
            (Some(true), Some(0), Some(false)),
            (Some(false), Some(221005), Some(true)),
            (None, None, None),
            (Some(true), Some(221005), None),
        ] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            db.record_quota_snapshot(&snapshot(now, enabled, remaining, payable), now)
                .unwrap();
            assert!(
                db.driver_availability()
                    .unwrap()
                    .blocked
                    .iter()
                    .any(|b| b.driver == "claude")
            );
        }
    }

    #[test]
    fn real_refusals_and_manual_caps_survive_payable_credits() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now, Some(true), Some(221005), Some(true)), now)
            .unwrap();
        db.set_driver_pacing_override("claude", boss_protocol::DriverPacingOverride::Cap { max_workers: 2 })
            .unwrap();
        assert_eq!(
            db.driver_pacing_snapshot(now)
                .unwrap()
                .iter()
                .find(|p| p.driver == "claude")
                .unwrap()
                .cap,
            Some(2)
        );
        db.record_driver_exhaustion(
            "claude",
            "credit-refusal",
            &crate::driver_exhaustion_tests::quota(Some(now + 3600)),
            now,
        )
        .unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .any(|b| b.driver == "claude")
        );
        db.record_quota_snapshot(&snapshot(now + 1, Some(true), Some(221005), Some(true)), now + 1)
            .unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .any(|b| b.driver == "claude")
        );
    }
    #[test]
    fn expired_refusal_releases_covered_plan_for_normal_and_review_allocation() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.record_quota_snapshot(&snapshot(now, Some(true), Some(221005), Some(true)), now)
            .unwrap();
        db.record_driver_exhaustion(
            "claude",
            "refused",
            &crate::driver_exhaustion_tests::quota(Some(now + 60)),
            now,
        )
        .unwrap();
        {
            let conn = db.connect().unwrap();
            assert!(super::super::available_drivers(&conn, &["claude"], None).is_err());
            assert!(super::super::available_drivers_for_review_pool(&conn, &["claude"], None).is_err());
            let mut raw = super::super::load_exhaustion(&conn).unwrap();
            let entry = raw.get_mut("claude").unwrap();
            assert!(entry.until_epoch_s > now + 60);
            entry.refusal_until_epoch_s = Some(now - 1);
            super::super::store(&conn, &raw).unwrap();
            assert!(super::super::available_drivers(&conn, &["claude"], None).is_ok());
            assert!(super::super::available_drivers_for_review_pool(&conn, &["claude"], None).is_ok());
        }
        db.set_claude_credit_aware(false).unwrap();
        assert!(
            db.driver_availability()
                .unwrap()
                .blocked
                .iter()
                .any(|b| b.driver == "claude")
        );
    }
    #[test]
    fn observation_refresh_only_reconciles_when_effective_credit_capacity_changes() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut sample = snapshot(now, Some(true), Some(221005), Some(true));
        db.set_claude_credit_aware(false).unwrap();
        let conn = db.connect().unwrap();
        assert!(!record(&conn, &sample.entries[0], now).unwrap());
        sample.entries[0].observed_at_epoch_s += 1;
        assert!(!record(&conn, &sample.entries[0], now + 1).unwrap());
        drop(conn);
        db.set_claude_credit_aware(true).unwrap();
        let conn = db.connect().unwrap();
        sample.entries[0].observed_at_epoch_s += 1;
        assert!(!record(&conn, &sample.entries[0], now + 2).unwrap());
        sample.entries[0].outcome = DriverQuotaOutcome::Unavailable {
            kind: boss_protocol::DriverQuotaFailureKind::Timeout,
            reason: "fixture".into(),
        };
        assert!(record(&conn, &sample.entries[0], now + 2).unwrap());
        assert!(!record(&conn, &sample.entries[0], now + 2).unwrap());
    }

    pub(super) fn codex_snapshot(now: i64, credits: Option<bool>) -> DriverQuotaSnapshot {
        let mut reading = DriverQuotaReading::from_windows(
            vec![
                DriverQuotaLimit::builder()
                    .id("codex:primary")
                    .label("primary")
                    .applies_to_dispatch(true)
                    .used_percent(100.0)
                    .window(DriverQuotaWindow::Weekly)
                    .resets_at_epoch_s(now + 7200)
                    .source("codex app-server")
                    .build(),
            ],
            0,
        );
        reading.credits = credits.map(|payable| DriverCreditState {
            claude: None,
            codex: Some(CodexCredits {
                unlimited: false,
                payable,
            }),
            enabled: None,
            remaining_credits: Some(if payable { 30091 } else { 0 }),
        });
        DriverQuotaSnapshot {
            entries: vec![DriverQuotaEntry {
                driver: "codex".into(),
                observed_at_epoch_s: now,
                outcome: DriverQuotaOutcome::Reading(reading),
            }],
            ..Default::default()
        }
    }

    fn codex_blocked(db: &crate::WorkDb) -> bool {
        db.driver_availability()
            .unwrap()
            .blocked
            .iter()
            .any(|b| b.driver == "codex")
    }

    #[test]
    fn codex_plan_exhaustion_holds_dispatch_only_without_payable_credits() {
        for (credits, held) in [(Some(true), false), (Some(false), true), (None, true)] {
            let (_dir, db) = crate::test_support::open_db();
            let now = boss_engine_utils::epoch_time::now_epoch_secs();
            db.record_quota_snapshot(&codex_snapshot(now, credits), now).unwrap();
            assert_eq!(codex_blocked(&db), held, "{credits:?}");
            assert_eq!(
                super::super::available_drivers(&db.connect().unwrap(), &["codex"], None).is_err(),
                held
            );
        }
    }

    #[test]
    fn codex_switch_restores_the_plan_hold_and_hides_credits_without_affecting_claude() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let snapshot = codex_snapshot(now, Some(true));
        db.record_quota_snapshot(&snapshot, now).unwrap();

        db.set_claude_credit_aware(false).unwrap();
        assert!(!codex_blocked(&db));
        let mut shown = snapshot.clone();
        db.annotate_usage_credit_capacity(&mut shown).unwrap();
        let DriverQuotaOutcome::Reading(reading) = &shown.entries[0].outcome else {
            panic!("reading")
        };
        assert!(
            reading
                .display_only_reason
                .as_deref()
                .unwrap()
                .contains("ChatGPT credits")
        );

        db.set_codex_credit_aware(false).unwrap();
        assert!(codex_blocked(&db));
        let mut shown = snapshot.clone();
        db.annotate_usage_credit_capacity(&mut shown).unwrap();
        let DriverQuotaOutcome::Reading(reading) = &shown.entries[0].outcome else {
            panic!("reading")
        };
        assert_eq!((reading.credits, reading.display_only_reason.as_deref()), (None, None));

        db.set_codex_credit_aware(true).unwrap();
        assert!(!codex_blocked(&db));
    }

    #[test]
    fn a_failed_codex_probe_drops_credit_coverage() {
        let (_dir, db) = crate::test_support::open_db();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        // A sample is applied only if newer than the last one.
        db.record_quota_snapshot(&codex_snapshot(now - 1, Some(true)), now)
            .unwrap();
        assert!(!codex_blocked(&db));
        let mut failed = codex_snapshot(now, None);
        failed.entries[0].outcome = DriverQuotaOutcome::Unavailable {
            kind: boss_protocol::DriverQuotaFailureKind::ProbeFailed,
            reason: "offline".into(),
        };
        db.record_quota_snapshot(&failed, now).unwrap();
        assert!(codex_blocked(&db));
    }
}

#[cfg(test)]
#[path = "credit_refusal_tests.rs"]
mod refusal_tests;
