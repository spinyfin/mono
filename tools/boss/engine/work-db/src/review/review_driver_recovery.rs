//! Recover unstarted reviewers from long provider holds without changing their
//! logical role, accepted reports, or the batch's immutable review target.
use anyhow::Result;
use boss_protocol::{
    CancelSource, ExecutionStatus, ReviewBatch, ReviewBatchMember, ReviewBatchMemberStatus, ReviewBatchPhase,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::driver_exhaustion::{DriverAllocationWait, available_drivers_for_review_pool, effective_exhaustion};
use crate::{PendingEvents, WorkDb, now_string, query_execution};

const KEY: &str = "review_driver_recovery";
/// Above the measured five-hour hold maximum (2h48m22s) and slot-wait p95
/// (31m). Unknown provider resets are not confused with retry deadlines.
pub(crate) const HOLD_THRESHOLD_SECS: i64 = 4 * 60 * 60;

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS review_driver_events (
           id INTEGER PRIMARY KEY, batch_id TEXT NOT NULL REFERENCES pr_review_batches(id) ON DELETE CASCADE,
           member_id TEXT NOT NULL REFERENCES pr_review_batch_members(id) ON DELETE CASCADE,
           execution_id TEXT, kind TEXT NOT NULL, summary TEXT NOT NULL, diagnostics TEXT NOT NULL,
           created_at TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS review_driver_events_batch ON review_driver_events(batch_id, id);
         CREATE INDEX IF NOT EXISTS review_driver_events_member ON review_driver_events(member_id, id);
         CREATE INDEX IF NOT EXISTS review_driver_batch_head
           ON pr_review_batches(cycle_root_id, phase, target_sha, generation DESC);
         CREATE TRIGGER IF NOT EXISTS review_driver_event_epoch AFTER INSERT ON review_driver_events
         BEGIN
           INSERT INTO board_review_epoch(work_item_id, epoch)
             SELECT cycle_root_id, 1 FROM pr_review_batches WHERE id=NEW.batch_id
             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;
         END;
         CREATE TRIGGER IF NOT EXISTS review_driver_batch_wait_epoch
         AFTER UPDATE OF quota_parked_reason ON pr_review_batches
         WHEN OLD.quota_parked_reason IS NOT NEW.quota_parked_reason
         BEGIN
           INSERT INTO board_review_epoch(work_item_id, epoch) VALUES(NEW.cycle_root_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;
         END;
         CREATE TRIGGER IF NOT EXISTS review_driver_execution_wait_epoch
         AFTER UPDATE OF dispatch_wait_reason, dispatch_not_before_source ON work_executions
         WHEN NEW.kind='pr_review' AND (OLD.dispatch_wait_reason IS NOT NEW.dispatch_wait_reason
           OR OLD.dispatch_not_before_source IS NOT NEW.dispatch_not_before_source)
         BEGIN
           INSERT INTO board_review_epoch(work_item_id, epoch) VALUES(NEW.work_item_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;
         END;",
    )?;
    Ok(())
}

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [KEY], |r| r.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

fn current_pair_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key='review_current_pair_fallback'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

pub(crate) fn record(
    conn: &Connection,
    member: &ReviewBatchMember,
    kind: &str,
    summary: &str,
    diagnostics: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO review_driver_events(batch_id, member_id, execution_id, kind, summary, diagnostics, created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            member.batch_id,
            member.id,
            member.execution_id,
            kind,
            summary,
            diagnostics,
            now_string()
        ],
    )?;
    tracing::info!(batch_id=%member.batch_id, execution_id=?member.execution_id, kind, summary, "review driver recovery");
    Ok(())
}

pub(crate) fn has_event(conn: &Connection, member: &ReviewBatchMember, kind: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM review_driver_events WHERE member_id=?1 AND kind=?2)",
        params![member.id, kind],
        |r| r.get(0),
    )?)
}

/// Stable cause label persisted on parked batches and members. It carries no
/// time-relative text, so re-parking an unchanged hold is a no-op rather than a
/// row rewrite every time a rounded "resets in" value ticks over.
pub(crate) fn hold_reason(conn: &Connection, driver: &str, wait: &DriverAllocationWait) -> Result<&'static str> {
    let entries = effective_exhaustion(conn)?;
    let entry = entries.get(driver);
    Ok(if wait.credentials {
        "credentials unavailable"
    } else if wait.admission.is_some() {
        "driver admission unavailable"
    } else if entry.is_some_and(|e| {
        let text = e.effective_refusal_message().to_ascii_lowercase();
        text.contains("rate limit") || text.contains("rate_limit") || text.contains("too many requests")
    }) {
        "rate limited"
    } else {
        "quota exhausted"
    })
}

/// Human summary for one-off recovery events; never includes provider stderr
/// (the raw refusal stays in driver exhaustion and in each event's
/// diagnostics). The relative reset text is computed now and never persisted
/// on a row that is compared for idempotency.
pub(crate) fn hold_summary(conn: &Connection, driver: &str, wait: &DriverAllocationWait) -> Result<String> {
    let reason = hold_reason(conn, driver, wait)?;
    let reset = reported_reset(conn, driver, wait)?;
    let suffix = reset.map_or_else(
        || ", reset unknown".to_owned(),
        |reset| {
            let seconds = (reset - boss_engine_utils::epoch_time::now_epoch_secs()).max(0);
            let (count, unit) = if seconds >= 86400 {
                ((seconds + 43200) / 86400, "day")
            } else if seconds >= 3600 {
                ((seconds + 1800) / 3600, "hour")
            } else {
                ((seconds + 59) / 60, "minute")
            };
            format!(", resets in ~{count} {unit}{}", if count == 1 { "" } else { "s" })
        },
    );
    Ok(format!("{reason}{suffix}"))
}

fn reported_reset(conn: &Connection, driver: &str, wait: &DriverAllocationWait) -> Result<Option<i64>> {
    if wait.credentials || wait.admission.is_some() {
        return Ok(None);
    }
    let entries = effective_exhaustion(conn)?;
    let Some(entry) = entries.get(driver) else {
        return Ok(None);
    };
    let refusal_known = entry.refusal_reset_reported.unwrap_or(entry.reset_reported);
    let known = if crate::review_quota_policy::enabled(conn)? {
        entry.reset_reported || (refusal_known && entry.active_refusal_until() == Some(wait.until_epoch_s))
    } else {
        refusal_known
    };
    Ok(known.then_some(wait.until_epoch_s))
}

pub(super) fn long_hold(conn: &Connection, driver: &str, wait: &DriverAllocationWait) -> Result<bool> {
    // Concurrency and pacing are slot waits, not provider exhaustion.
    if wait.kiro_concurrency {
        return Ok(false);
    }
    if !wait.credentials && wait.admission.is_none() && !effective_exhaustion(conn)?.contains_key(driver) {
        return Ok(false);
    }
    Ok(reported_reset(conn, driver, wait)?
        .is_none_or(|reset| reset - boss_engine_utils::epoch_time::now_epoch_secs() > HOLD_THRESHOLD_SECS))
}

fn replacement(
    conn: &Connection,
    member: &ReviewBatchMember,
    execution_id: &str,
    current_pair: bool,
    wait: &mut DriverAllocationWait,
) -> Result<Option<String>> {
    let split = crate::driver_allocation::load_driver_traffic_split_conn(conn)?;
    let pair = crate::review_drivers::load_review_drivers_conn(conn)?;
    let mut candidates = if current_pair {
        pair.drivers.to_vec()
    } else {
        Vec::new()
    };
    for driver in crate::review_drivers::eligible_review_drivers() {
        if !candidates.contains(&driver) {
            candidates.push(driver);
        }
    }
    let funded: Vec<&str> = candidates
        .iter()
        .map(String::as_str)
        .filter(|d| {
            *d != member.requested_driver
                && ((current_pair && pair.drivers.iter().any(|p| p == d))
                    || split.driver_for_bucket_among(0, &[*d]).is_ok())
        })
        .collect();
    let available = match available_drivers_for_review_pool(conn, &funded, Some(execution_id)) {
        Ok(available) => available.available,
        Err(error) if error.is::<DriverAllocationWait>() => {
            let fallback = error.downcast::<DriverAllocationWait>().expect("checked wait");
            wait.drivers.extend(fallback.drivers);
            wait.until_epoch_s = wait.until_epoch_s.min(fallback.until_epoch_s);
            wait.credentials |= fallback.credentials;
            wait.kiro_concurrency |= fallback.kiro_concurrency;
            wait.bedrock_concurrency |= fallback.bedrock_concurrency;
            wait.openrouter_concurrency |= fallback.openrouter_concurrency;
            if wait.bedrock_budget.is_none() {
                wait.bedrock_budget = fallback.bedrock_budget;
            }
            if let Some(admission) = fallback.admission {
                if let Some(existing) = &mut wait.admission {
                    existing.drivers.extend(admission.drivers);
                    existing.refusal.push_str("; ");
                    existing.refusal.push_str(&admission.refusal);
                } else {
                    wait.admission = Some(admission);
                }
            }
            return Ok(None);
        }
        Err(error) if error.is::<crate::DriverPacingSlotWait>() => return Ok(None),
        Err(error) => return Err(error),
    };
    let members = crate::review_batches::review_batch_members_in(conn, &member.batch_id)?;
    let mut used: Vec<&str> = members
        .iter()
        .filter(|m| m.id != member.id)
        .map(|m| m.requested_driver.as_str())
        .collect();
    // Insertion allocates each execution before the next member is inserted.
    // Include the configured pair so creation preserves diversity too.
    if members.len() == 1
        && crate::review_batches::review_batch_by_id_in(conn, &member.batch_id)?
            .is_some_and(|batch| !current_pair || !batch.single_reviewer)
    {
        used.extend(pair.drivers.iter().map(String::as_str));
    }
    let diverse: Vec<&str> = available.iter().copied().filter(|d| !used.contains(d)).collect();
    let choices = if diverse.is_empty() { &available } else { &diverse };
    if choices.is_empty() {
        return Ok(None);
    }
    // Configured reviewers are explicit selections, independent of mainline
    // traffic shares. Prefer the current pair, then the funded fallback set.
    if current_pair {
        return Ok(Some(choices[0].to_owned()));
    }
    Ok(Some(
        split
            .driver_for_bucket_among(crate::driver_allocation::hash_bucket(&member.id), choices)?
            .to_owned(),
    ))
}

/// Called by the same allocation path on creation, dispatch and parked-batch
/// re-evaluation. Roles identify report slots, not the driver after a move.
pub(crate) fn resolve(conn: &Connection, member: &ReviewBatchMember, execution_id: &str) -> Result<String> {
    let current_pair = current_pair_enabled(conn)?
        && crate::review_batches::review_batch_by_id_in(conn, &member.batch_id)?
            .is_some_and(|batch| batch.phase == ReviewBatchPhase::PreMerge);
    // A completed move is permanent, including when the switch is disabled.
    let reassigned = has_event(conn, member, "reassigned")?;
    if !current_pair && !reassigned && !enabled(conn)? {
        return super::light_review_fallback::resolve(conn, member, execution_id);
    }
    // The pool check can consume a one-shot probe for this execution, so run
    // it exactly once and reuse its verdict below.
    let mut checked = None;
    if !current_pair && !reassigned && super::light_review_fallback::applies(conn, member, execution_id)? {
        // Solo light pre-merge reviews keep their immediate Claude-to-agy
        // fallback (which also restores Claude when it is switched off).
        // Long-hold reassignment covers every other unstarted member, and a
        // solo member the fallback leaves waiting once it is switched off.
        match super::light_review_fallback::resolve(conn, member, execution_id) {
            Err(error) if !super::light_review_fallback::enabled(conn)? && error.is::<DriverAllocationWait>() => {
                checked = Some(error);
            }
            result => return result,
        }
    }
    let error = match checked {
        Some(error) => error,
        None => {
            match available_drivers_for_review_pool(conn, &[member.requested_driver.as_str()], Some(execution_id)) {
                Ok(_) => return Ok(member.requested_driver.clone()),
                Err(error) => error,
            }
        }
    };
    let Some(wait) = error.downcast_ref::<DriverAllocationWait>() else {
        return Err(error);
    };
    let mutable = member.status == ReviewBatchMemberStatus::Pending
        && query_execution(conn, execution_id)?
            .is_some_and(|e| e.status == ExecutionStatus::Ready && e.started_at.is_none());
    if !mutable || (!current_pair && (!enabled(conn)? || !long_hold(conn, &member.requested_driver, wait)?)) {
        return Err(error);
    }
    let mut combined_wait = wait.clone();
    let Some(driver) = replacement(conn, member, execution_id, current_pair, &mut combined_wait)? else {
        return Err(combined_wait.into());
    };
    let batch = crate::review_batches::review_batch_by_id_in(conn, &member.batch_id)?.expect("member batch");
    let registry = boss_engine_driver::DriverRegistry::default();
    let tier = if current_pair && batch.single_reviewer {
        boss_engine_effort::review_role_defaults(boss_engine_effort::ReviewSpawnRole::Solo)
            .model_tier
            .ok_or_else(|| anyhow::anyhow!("solo role defines a review model tier"))?
    } else {
        batch.classification.profile.model_tier()
    };
    let model = (registry
        .get(&driver)
        .expect("eligible driver")
        .descriptor()
        .model_menu
        .review_model_for_tier)(tier);
    let summary = format!(
        "Reviewer moved from {} to {driver}: {} {}",
        member.requested_driver,
        member.requested_driver,
        hold_summary(conn, &member.requested_driver, wait)?
    );
    let diagnostics = effective_exhaustion(conn)?
        .get(&member.requested_driver)
        .map(|e| e.effective_refusal_message().to_owned())
        .unwrap_or_else(|| error.to_string());
    conn.execute(
        "UPDATE pr_review_batch_members SET requested_driver=?2, resolved_model=?3, updated_at=?4 WHERE id=?1",
        params![member.id, driver, model, now_string()],
    )?;
    record(conn, member, "reassigned", &summary, &diagnostics)?;
    Ok(driver)
}

/// Whether the execution was cancelled by an operator surface (app, CLI or
/// bossctl) rather than by the engine's own cleanup.
pub(super) fn explicit_cancel(conn: &Connection, execution_id: &str) -> Result<bool> {
    let source: Option<String> = conn.query_row(
        "SELECT cancel_source FROM work_executions WHERE id=?1",
        [execution_id],
        |r| r.get(0),
    )?;
    Ok(source.as_deref().is_some_and(|source| {
        [CancelSource::App, CancelSource::BossCli, CancelSource::Bossctl]
            .iter()
            .any(|surface| surface.as_str() == source)
    }))
}

/// Repair dangling cancelled executions before quota evaluation. Retain the
/// cancelled execution and its event; only its pending member gets a fresh run.
pub(crate) fn reconcile(tx: &Transaction<'_>, batch: &ReviewBatch, pending: &mut PendingEvents) -> Result<bool> {
    if !enabled(tx)? {
        return Ok(false);
    }
    for member in crate::review_batches::review_batch_members_in(tx, &batch.id)? {
        if member.status != ReviewBatchMemberStatus::Pending {
            continue;
        }
        let Some(id) = member.execution_id.as_deref() else {
            continue;
        };
        let Some(exec) = query_execution(tx, id)? else {
            continue;
        };
        if exec.status != ExecutionStatus::Cancelled {
            continue;
        }
        // An explicit cancel from a client surface is a decision not to run
        // this reviewer. Honour it by dropping the member when a completed
        // report exists (see `finish_if_all_held`); with nothing completed,
        // fall through and re-create it so the review can still finish.
        if explicit_cancel(tx, id)?
            && crate::review_batches::review_batch_members_in(tx, &batch.id)?
                .iter()
                .any(|m| m.status == ReviewBatchMemberStatus::Reported && m.role.leaf_driver_slug().is_some())
        {
            continue;
        }
        let replacement = crate::insert_execution(
            tx,
            crate::CreateExecutionInput::builder()
                .work_item_id(exec.work_item_id)
                .kind(boss_protocol::ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(exec.repo_remote_url)
                .build(),
        )?;
        record(
            tx,
            &member,
            "cancelled",
            "Cancelled reviewer execution replaced; checking driver availability",
            "execution cancelled",
        )?;
        tx.execute(
            "UPDATE pr_review_batch_members SET execution_id=?2, updated_at=?3 WHERE id=?1",
            params![member.id, replacement.id, now_string()],
        )?;
        crate::stage_execution_status_changed(pending, &replacement);
    }
    super::review_driver_completion::finish_if_all_held(tx, batch, pending)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the live kill switch before the scheduler next evaluates batches.
    pub fn set_review_driver_recovery(&self, value: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![KEY, value.to_string()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "review_driver_recovery_tests.rs"]
mod tests;
