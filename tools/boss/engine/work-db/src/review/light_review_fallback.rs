//! Re-resolve an unstarted solo review without creating another member or attempt.
use anyhow::{Result, anyhow};
use boss_engine_effort::{ReviewSpawnRole, review_role_defaults};
use boss_protocol::{
    ExecutionStatus, ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase,
    ReviewBatchStatus,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::driver_exhaustion::{
    available_drivers_for_review_pool, driver_blocking_until, driver_refusal_blocking_until, effective_exhaustion,
};
use crate::{PendingEvents, WorkDb, commit_and_publish, now_string, query_execution};

const KEY: &str = "light_review_agy_fallback";

pub(super) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [KEY], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Check availability and persist the actual reviewer identity before allocation.
/// Claimed/running attempts retain their launch configuration. Solo retries may
/// change driver, but their attempt number and previous reports remain intact.
fn is_mutable_solo(conn: &Connection, member: &ReviewBatchMember, execution_id: &str) -> Result<bool> {
    let batch = crate::review_batches::review_batch_by_id_in(conn, &member.batch_id)?;
    let execution = query_execution(conn, execution_id)?;
    Ok(batch.as_ref().is_some_and(|batch| {
        batch.phase == ReviewBatchPhase::PreMerge
            && batch.single_reviewer
            && batch.status == ReviewBatchStatus::Collecting
    }) && member.status == ReviewBatchMemberStatus::Pending
        && member.role.leaf_driver_slug().is_some()
        && execution
            .is_some_and(|execution| execution.status == ExecutionStatus::Ready && execution.started_at.is_none()))
}

/// Whether the member is an unstarted solo light pre-merge review, the only
/// shape this fallback re-resolves.
pub(super) fn applies(conn: &Connection, member: &ReviewBatchMember, execution_id: &str) -> Result<bool> {
    is_mutable_solo(conn, member, execution_id)
}

pub(crate) fn resolve(conn: &Connection, member: &ReviewBatchMember, execution_id: &str) -> Result<String> {
    let mutable_solo = is_mutable_solo(conn, member, execution_id)?;
    if !mutable_solo {
        available_drivers_for_review_pool(conn, &[member.requested_driver.as_str()], Some(execution_id))?;
        return Ok(member.requested_driver.clone());
    }

    // This also reconciles expired quota snapshots. Credential or CLI failures
    // alone do not trigger the quota fallback.
    let claude = match available_drivers_for_review_pool(conn, &["claude"], Some(execution_id)) {
        Err(error) if !error.is::<crate::DriverAllocationWait>() => return Err(error),
        result => result,
    };
    let blocking_until = if crate::review_quota_policy::enabled(conn)? {
        driver_blocking_until
    } else {
        driver_refusal_blocking_until
    };
    let exhausted = claude.is_err()
        && blocking_until(
            &effective_exhaustion(conn)?,
            "claude",
            Some(execution_id),
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .is_some();
    let fallback = enabled(conn)? && exhausted;
    let driver = if fallback { "agy" } else { "claude" };
    let role = if fallback {
        ReviewBatchMemberRole::AgyReviewer
    } else {
        ReviewBatchMemberRole::ClaudeReviewer
    };
    let registry = boss_engine_driver::DriverRegistry::default();
    let menu = &registry
        .get(driver)
        .expect("registered review driver")
        .descriptor()
        .model_menu;
    let defaults = review_role_defaults(ReviewSpawnRole::Solo);
    let effort = defaults
        .fixed_effort
        .ok_or_else(|| anyhow!("solo role defines a fixed effort"))?;
    let model = if fallback {
        boss_engine_driver::live_agy_review_member_model(driver, role, true)
            .ok_or_else(|| anyhow!("agy light fallback defines a model"))?
    } else {
        (menu.review_model_for_tier)(
            defaults
                .model_tier
                .ok_or_else(|| anyhow!("solo role defines a review model tier"))?,
        )
    };
    conn.execute(
        "UPDATE pr_review_batch_members SET requested_driver=?2, resolved_model=?3, role=?4, provider_effort=?5, updated_at=?6
         WHERE id=?1 AND (requested_driver != ?2 OR resolved_model != ?3 OR role != ?4 OR provider_effort != ?5)",
        params![member.id, driver, model, role.as_str(), effort.as_str(), now_string()],
    )?;
    if fallback {
        // Both candidates are included so quota/credential parking names both.
        available_drivers_for_review_pool(conn, &["claude", "agy"], Some(execution_id))?;
    } else {
        claude?;
    }
    Ok(driver.to_owned())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Apply the live kill switch and reconcile already parked/queued reviews.
    pub fn set_light_review_agy_fallback(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![KEY, enabled.to_string()],
        )?;
        let mut pending = PendingEvents::new();
        crate::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}

/// Shared card caption for pending fallback members, including family cards.
/// The caller binds the execution id (or supplies its SQL column expression).
pub(crate) fn queued_label_sql(execution: &str) -> String {
    format!(
        "SELECT summary FROM (SELECT events.summary FROM review_driver_events events
             JOIN pr_review_batch_members member ON member.id=events.member_id
             JOIN pr_review_batches batch ON batch.id=member.batch_id
             WHERE member.execution_id={execution} AND events.kind='reassigned'
               AND batch.quota_parked_reason IS NULL ORDER BY events.id DESC LIMIT 1)
         UNION ALL SELECT 'Light review queued with agy (' || m.resolved_model || '); Claude quota fallback'
             FROM pr_review_batch_members m JOIN pr_review_batches b ON b.id = m.batch_id
             WHERE m.execution_id = {execution} AND b.phase = 'pre_merge' AND b.single_reviewer != 0
               AND m.requested_driver = 'agy' AND b.quota_parked_reason IS NULL LIMIT 1"
    )
}
