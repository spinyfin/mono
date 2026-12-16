//! A fresh credit observation can cover plan holds, never a failed request.
//! Keep raw plan holds intact so flag rollback and stale observations are immediate.
use super::*;
use boss_protocol::{DriverCreditState, DriverQuotaEntry, DriverQuotaOutcome};

const KEY: &str = "claude_credit_observation";
const FLAG: &str = "claude_credit_aware";

pub(super) fn record(conn: &Connection, entry: &DriverQuotaEntry, now: i64) -> Result<bool> {
    if entry.driver != "claude" {
        return Ok(false);
    }
    let credit = match &entry.outcome {
        DriverQuotaOutcome::Reading(reading) => reading.credits,
        DriverQuotaOutcome::Unavailable { .. } => None,
    };
    let value = serde_json::to_string(&(entry.observed_at_epoch_s, credit))?;
    let was_available = available(conn, now)?;
    conn.execute(
        "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![KEY, value],
    )?;
    Ok(was_available != available(conn, now)?)
}

pub(crate) fn available(conn: &Connection, now: i64) -> Result<bool> {
    let flag: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [FLAG], |r| r.get(0))
        .optional()?;
    if flag.as_deref() == Some("false") {
        return Ok(false);
    }
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let (observed, credit): (i64, Option<DriverCreditState>) = serde_json::from_str(&raw)?;
    Ok(observed <= now
        && now.saturating_sub(observed) <= CLAUDE_CREDIT_FRESH_SECS
        && credit.is_some_and(DriverCreditState::claude_available))
}

pub(super) fn project(conn: &Connection, entries: &mut BTreeMap<String, DriverExhaustion>) -> Result<()> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if !available(conn, now)? {
        return Ok(());
    }
    if let Some(entry) = entries.get_mut("claude") {
        if let Some(until) = entry.active_refusal_until() {
            // Project only the runtime refusal; retain the raw plan for rollback.
            entry.until_epoch_s = until;
            entry.reset_reported = entry.refusal_reset_is_reported();
            entry.probe_execution_id = entry.effective_refusal_probe().map(str::to_owned);
            entry.provider_message = entry.effective_refusal_message().to_owned();
            if until <= now && entry.reset_reported {
                entries.remove("claude");
            }
        } else {
            entries.remove("claude");
        }
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Runtime flag mirror; recompute waiting work from the preserved raw plan.
    pub fn set_claude_credit_aware(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![FLAG, enabled.to_string()],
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
    pub fn annotate_claude_credit_capacity(&self, snapshot: &mut boss_protocol::DriverQuotaSnapshot) -> Result<()> {
        let conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if !available(&conn, now)? {
            return Ok(());
        }
        let entries = super::effective_exhaustion(&conn)?;
        if super::driver_blocking_until(&entries, "claude", None, now).is_some() {
            return Ok(());
        }
        for entry in &mut snapshot.entries {
            if entry.driver == "claude"
                && entry.observed_at_epoch_s <= now
                && now.saturating_sub(entry.observed_at_epoch_s) <= CLAUDE_CREDIT_FRESH_SECS
                && let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome
                && reading.credits.is_some_and(DriverCreditState::claude_available)
                && reading
                    .windows
                    .iter()
                    .any(|w| w.applies_to_dispatch && w.exhausted_at(now))
            {
                reading.display_only_reason =
                    Some("Running on usage credits; plan quota does not pause dispatch.".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        ClaudeUsageCredits, DriverQuotaLimit, DriverQuotaReading, DriverQuotaSnapshot, DriverQuotaWindow,
    };

    fn snapshot(now: i64, enabled: Option<bool>, remaining: Option<u64>, payable: Option<bool>) -> DriverQuotaSnapshot {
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
        assert!(!available(&db.connect().unwrap(), now + CLAUDE_CREDIT_FRESH_SECS + 1).unwrap());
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
}
