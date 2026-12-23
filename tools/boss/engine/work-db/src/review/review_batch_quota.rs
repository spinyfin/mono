//! Review-pool driver availability, quota/refusal batch parking, reservation
//! release, and re-admission.
//!
//! Review-pool members keep their configured driver, except unstarted solo
//! reviews may use the light agy quota fallback. With `review_quota_hold`
//! enabled, they honor the same quota snapshots as mainline allocation.
//! With the kill switch off, only actual driver refusals hold reviews.
//!
//! When a review member's driver is unavailable, the batch must not hold
//! its review-pool reservation while it cannot make progress: it parks with a
//! visible reason (`waiting for reviewer driver: DRIVER: REASON`), releases
//! its reservation units, and re-admits once the driver works again and pool
//! reservation capacity allows.

use std::collections::BTreeMap;

use anyhow::Result;
use boss_engine_driver::HardDriverRefusal;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION, DISPATCH_WAIT_REASON_DRIVER_QUOTA,
    DISPATCH_WAIT_REASON_REVIEW_RESERVATION, DISPATCH_WAIT_REASON_UNCLASSIFIED,
};
use boss_protocol::{
    ExecutionKind, ExecutionStatus, ReviewBatch, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase,
    ReviewBatchStatus,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::driver_exhaustion::{
    DriverAllocationWait, DriverExhaustion, available_drivers_for_review_pool, effective_exhaustion,
    record_hard_driver_refusal_in,
};
use crate::review_batch_solo::{
    SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS, can_admit_review_batch_for_units_in_tx, reservation_capacity,
};
use crate::review_batches::{
    POST_MERGE_BATCH_RESERVATION_UNITS, PRE_MERGE_BATCH_RESERVATION_UNITS, REVIEW_BATCH_COLUMNS, map_review_batch,
    pre_merge_dispatch_hold_on, review_batch_by_id_in, review_batch_members_in,
};
use crate::{
    PendingEvents, WorkDb, commit_and_publish, now_string, query_execution, query_task, stage_execution_status_changed,
};

pub(crate) const MIGRATION_ID: &str = "20261204_2230_review_batch_driver_park";

/// Add driver-refusal park columns to `pr_review_batches`.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "pr_review_batches", "quota_parked_reason")? {
        conn.execute_batch("ALTER TABLE pr_review_batches ADD COLUMN quota_parked_reason TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "pr_review_batches", "quota_parked_until")? {
        conn.execute_batch("ALTER TABLE pr_review_batches ADD COLUMN quota_parked_until INTEGER")?;
    }
    Ok(())
}

/// Summary of one reconciliation sweep over live review batches and review
/// executions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReviewBatchQuotaReconcileOutcome {
    /// Already-live review executions cleared from a recovered quota hold
    /// so they can dispatch immediately.
    pub unblocked: usize,
    /// Live batches parked (releasing their pool reservations) because their
    /// pinned driver is unavailable and no other member can progress.
    pub parked: usize,
    /// Previously parked batches re-admitted once their driver recovered and
    /// pool reservation capacity allowed.
    pub readmitted: usize,
}

impl ReviewBatchQuotaReconcileOutcome {
    /// True when the scheduler should be kicked so newly runnable reviews start.
    pub fn should_kick_scheduler(&self) -> bool {
        self.unblocked > 0 || self.readmitted > 0
    }
}

/// Format the user-visible reason shown on parked review batches, cards, and
/// `bossctl review live-batches`.
pub(crate) fn format_reviewer_driver_park_reason(
    driver_reasons: &BTreeMap<String, String>,
    cause: ParkCause,
) -> String {
    let fallback = "driver unavailable";
    let parts: Vec<String> = driver_reasons
        .iter()
        .map(|(driver, reason)| {
            let trimmed = reason.trim();
            let detail = if trimmed.is_empty() { fallback } else { trimmed };
            format!("{driver}: {detail}")
        })
        .collect();
    // Keep deadlines in structured state rather than labels so consumers can
    // render local times without rewriting the batch on every evaluation.
    let tail = match cause {
        ParkCause::Quota => "; quota reset or retry pending".to_owned(),
        ParkCause::Admission => ADMISSION_PARK_SUFFIX.to_owned(),
        ParkCause::Mixed => format!("; quota reset or retry pending{ADMISSION_PARK_SUFFIX}"),
    };
    format!("waiting for reviewer driver: {}{tail}", parts.join("; "))
}

/// Why a review batch's members cannot start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkCause {
    /// Provider quota or a hard driver refusal.
    Quota,
    /// Every held driver's CLI refused admission.
    Admission,
    /// Some drivers are held by quota and others by CLI admission.
    Mixed,
}

impl ParkCause {
    /// The persisted wait reason stamped on parked member executions.
    fn source(self) -> &'static str {
        match self {
            Self::Quota => DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            Self::Admission | Self::Mixed => DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
        }
    }
}

/// Suffix appended to a parked batch's reason when CLI admission is part of
/// the cause. Provider-supplied quota refusal messages appear before the
/// structured `; <tail>` suffix, so suffix matching cannot be spoofed by free
/// text in a quota refusal.
const ADMISSION_PARK_SUFFIX: &str = "; CLI admission pending";
const RESERVATION_PARK_REASON: &str = "waiting for review pool reservation capacity";

/// The wait code a parked batch's stored reason belongs to. The reason is the
/// only thing the card queries read, so the cause travels in its structured
/// suffix.
pub(crate) fn parked_wait_code(reason: &str) -> &'static str {
    if reason == RESERVATION_PARK_REASON || reason.ends_with("; waiting for review-pool reservation") {
        DISPATCH_WAIT_REASON_REVIEW_RESERVATION
    } else if reason.ends_with(ADMISSION_PARK_SUFFIX) {
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
    } else {
        DISPATCH_WAIT_REASON_DRIVER_QUOTA
    }
}

/// Everything needed to park a batch and stamp its members.
pub(crate) struct ParkPlan {
    pub(crate) until: i64,
    pub(crate) reason: String,
    pub(crate) cause: ParkCause,
}

fn batch_reservation_units(batch: &ReviewBatch) -> i64 {
    match batch.phase {
        ReviewBatchPhase::PostMerge => POST_MERGE_BATCH_RESERVATION_UNITS,
        ReviewBatchPhase::PreMerge if batch.single_reviewer => SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS,
        ReviewBatchPhase::PreMerge => PRE_MERGE_BATCH_RESERVATION_UNITS,
    }
}

fn combine_driver_refusals(
    conn: &Connection,
    credentials: &BTreeMap<String, crate::driver_credentials::DriverCredentialFailure>,
    entries: &BTreeMap<String, DriverExhaustion>,
    waits: &[DriverAllocationWait],
) -> Result<Option<ParkPlan>> {
    if waits.is_empty() {
        return Ok(None);
    }
    let mut driver_reasons = BTreeMap::new();
    let mut quota_until = i64::MAX;
    let mut retry_until = i64::MAX;
    let (mut any_quota, mut any_admission) = (false, false);
    for wait in waits {
        if wait.quota_drivers().is_empty() {
            retry_until = retry_until.min(wait.until_epoch_s);
        } else {
            any_quota = true;
            quota_until = quota_until.min(wait.until_epoch_s);
        }
        for driver in &wait.drivers {
            let reason = if super::review_driver_recovery::enabled(conn)? {
                any_admission |= wait.admission.is_some();
                super::review_driver_recovery::hold_reason(conn, driver, wait)?.to_owned()
            } else {
                match &wait.admission {
                    _ if credentials.contains_key(crate::driver_credentials::credential_owner(driver)) => {
                        format!(
                            "credentials unavailable: {}",
                            credentials[crate::driver_credentials::credential_owner(driver)].reason
                        )
                    }
                    Some(hold) if hold.drivers.contains(driver) => {
                        any_admission = true;
                        format!("CLI admission refused: {}", hold.refusal)
                    }
                    _ => entries
                        .get(driver)
                        .map(|entry| entry.effective_refusal_message().to_owned())
                        .unwrap_or_default(),
                }
            };
            driver_reasons.entry(driver.clone()).or_insert(reason);
        }
    }
    let cause = match (any_quota, any_admission) {
        (true, true) => ParkCause::Mixed,
        (false, true) => ParkCause::Admission,
        _ => ParkCause::Quota,
    };
    let until = if any_quota { quota_until } else { retry_until };
    let reason = format_reviewer_driver_park_reason(&driver_reasons, cause);
    Ok(Some(ParkPlan { until, reason, cause }))
}

/// Stamp one parked member. Returns whether the row changed; an unchanged
/// stamp neither writes nor announces anything.
fn stamp_parked_member_in_tx(
    tx: &Transaction<'_>,
    exec_id: &str,
    plan: &ParkPlan,
    pending: &mut PendingEvents,
) -> Result<bool> {
    let until = plan.until.to_string();
    let source = plan.cause.source();
    let current: Option<(Option<String>, Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT dispatch_not_before, dispatch_not_before_source, dispatch_wait_reason
             FROM work_executions WHERE id = ?1 AND status = 'ready'",
            [exec_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((current_until, current_source, current_label)) = current else {
        return Ok(false);
    };
    if current_until.as_deref() == Some(until.as_str())
        && current_source.as_deref() == Some(source)
        && current_label.as_deref() == Some(plan.reason.as_str())
    {
        return Ok(false);
    }
    tx.execute(
        "UPDATE work_executions
         SET dispatch_not_before = ?2,
             dispatch_not_before_source = ?3,
             dispatch_wait_reason = ?4
         WHERE id = ?1 AND status = 'ready'",
        params![exec_id, until, source, plan.reason],
    )?;
    if let Some(updated) = query_execution(tx, exec_id)? {
        stage_execution_status_changed(pending, &updated);
    }
    Ok(true)
}

/// Name a recovered member's wait as pool capacity, without a quota deadline.
/// Idempotent: an already-stamped `review_reservation` keeps its `since`.
fn stamp_reservation_wait_in_tx(tx: &Transaction<'_>, exec_id: &str, pending: &mut PendingEvents) -> Result<()> {
    let now = now_string();
    let changed = tx.execute(
        "UPDATE work_executions
         SET dispatch_not_before = NULL,
             dispatch_not_before_source = NULL,
             dispatch_wait_blocker_id = NULL,
             dispatch_wait_since = CASE
                 WHEN dispatch_wait_reason IS ?2 THEN dispatch_wait_since
                 ELSE ?3
             END,
             dispatch_wait_reason = ?2
         WHERE id = ?1 AND status = 'ready'
           AND (dispatch_wait_reason IS NOT ?2
                OR dispatch_not_before IS NOT NULL
                OR dispatch_not_before_source IS NOT NULL
                OR dispatch_wait_blocker_id IS NOT NULL
                OR dispatch_wait_since IS NULL)",
        params![exec_id, DISPATCH_WAIT_REASON_REVIEW_RESERVATION, now],
    )?;
    if changed > 0
        && let Some(updated) = query_execution(tx, exec_id)?
    {
        stage_execution_status_changed(pending, &updated);
    }
    Ok(())
}

/// Park `batch` and stamp its blocked members for `waits`. Idempotent: when
/// the batch and members already carry this park nothing is written, so a
/// scheduler heartbeat that finds the same wait costs no write and no event.
/// An admission-only recheck deadline still in the future is kept instead of
/// rolling forward. Returns the plan when anything changed.
pub(crate) fn park_batch_for_waits_in_tx(
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    exec_ids: &[String],
    waits: &[DriverAllocationWait],
    pending: &mut PendingEvents,
) -> Result<Option<ParkPlan>> {
    let entries = effective_exhaustion(tx)?;
    let Some(mut plan) = combine_driver_refusals(tx, &crate::driver_credentials::active(tx)?, &entries, waits)? else {
        return Ok(None);
    };
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if plan.cause == ParkCause::Admission
        && let Some(existing) = batch.quota_parked_until
        && existing > now
        && existing <= plan.until
    {
        plan.until = existing;
    }
    let mut wrote = false;
    if batch.quota_parked_reason.as_deref() != Some(plan.reason.as_str())
        || batch.quota_parked_until != Some(plan.until)
    {
        tx.execute(
            "UPDATE pr_review_batches
             SET quota_parked_reason = ?2,
                 quota_parked_until = ?3,
                 updated_at = ?4
             WHERE id = ?1 AND status NOT IN ('completed', 'failed')",
            params![batch.id, plan.reason, plan.until, now_string()],
        )?;
        wrote = true;
    }
    for exec_id in exec_ids {
        wrote |= stamp_parked_member_in_tx(tx, exec_id, &plan, pending)?;
    }
    Ok(wrote.then_some(plan))
}

/// Evaluate one live unparked batch (`collecting`/`supervising`): clear any
/// recovered holds on its pending members, or park the batch and release
/// its pool reservation when every remaining member is quota/refusal blocked.
pub(crate) fn reconcile_single_review_batch_for_quota_in_tx(
    tx: &Transaction<'_>,
    batch_id: &str,
    pending: &mut PendingEvents,
) -> Result<ReviewBatchQuotaReconcileOutcome> {
    let Some(batch) = review_batch_by_id_in(tx, batch_id)? else {
        return Ok(ReviewBatchQuotaReconcileOutcome::default());
    };
    if !matches!(
        batch.status,
        ReviewBatchStatus::Collecting | ReviewBatchStatus::Supervising
    ) || batch.quota_parked_reason.is_some()
    {
        return Ok(ReviewBatchQuotaReconcileOutcome::default());
    }
    reconcile_unparked_batch_in_tx(tx, &batch, pending)
}

fn reconcile_unparked_batch_in_tx(
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    pending: &mut PendingEvents,
) -> Result<ReviewBatchQuotaReconcileOutcome> {
    if super::review_driver_recovery::reconcile(tx, batch, pending)? {
        return Ok(ReviewBatchQuotaReconcileOutcome {
            unblocked: 1,
            ..Default::default()
        });
    }
    let members = review_batch_members_in(tx, &batch.id)?;
    let mut outcome = ReviewBatchQuotaReconcileOutcome::default();
    let mut in_flight = false;
    let mut runnable_pending = 0usize;
    let mut blocked_exec_ids = Vec::new();
    let mut blocked_waits = Vec::new();

    for member in &members {
        let Some(exec_id) = member.execution_id.as_deref() else {
            if member.status == ReviewBatchMemberStatus::Running {
                in_flight = true;
            }
            continue;
        };
        let Some(exec) = query_execution(tx, exec_id)? else {
            continue;
        };
        if matches!(
            exec.status,
            ExecutionStatus::Claimed | ExecutionStatus::Running | ExecutionStatus::WaitingHuman
        ) {
            in_flight = true;
            continue;
        }
        if member.status == ReviewBatchMemberStatus::Pending
            && exec.status == ExecutionStatus::Ready
            && exec.started_at.is_none()
        {
            let not_before_source: Option<String> = tx.query_row(
                "SELECT dispatch_not_before_source FROM work_executions WHERE id = ?1",
                [exec_id],
                |row| row.get(0),
            )?;
            let had_quota_hold = matches!(
                not_before_source.as_deref(),
                Some(DISPATCH_WAIT_REASON_DRIVER_QUOTA | DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION)
            );
            let wait_before = exec.dispatch_wait_reason.clone();
            match crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(tx, exec_id) {
                Ok(_) => {
                    runnable_pending += 1;
                    if had_quota_hold {
                        outcome.unblocked += 1;
                    }
                    if let Some(updated_exec) = query_execution(tx, exec_id)?
                        && (had_quota_hold || updated_exec.dispatch_wait_reason != wait_before)
                    {
                        stage_execution_status_changed(pending, &updated_exec);
                    }
                }
                Err(err) => match err.downcast::<DriverAllocationWait>() {
                    Ok(wait) => {
                        if super::review_driver_recovery::enabled(tx)?
                            && let Some(plan) = combine_driver_refusals(
                                tx,
                                &crate::driver_credentials::active(tx)?,
                                &effective_exhaustion(tx)?,
                                std::slice::from_ref(&wait),
                            )?
                        {
                            stamp_parked_member_in_tx(tx, exec_id, &plan, pending)?;
                        }
                        blocked_exec_ids.push(exec_id.to_owned());
                        blocked_waits.push(wait);
                    }
                    Err(err) if err.downcast_ref::<crate::DriverAllocationRefused>().is_some() => {}
                    Err(err) => return Err(err),
                },
            }
            continue;
        }
        // A member just orphaned by `requeue_provider_limit` awaiting its
        // role-scoped retry cannot make progress while its driver is actively
        // refused; park the batch immediately instead of holding its
        // reservation until the retry sweep runs. Match the recovery sweep's
        // attempt limits so a final-attempt orphan remains visible to the
        // stale-batch reaper rather than waiting for a retry that cannot exist.
        if matches!(
            member.status,
            ReviewBatchMemberStatus::Pending | ReviewBatchMemberStatus::Running
        ) && exec.status == ExecutionStatus::Orphaned
            && (member.attempt < 2
                || member.role == ReviewBatchMemberRole::Supervisor
                || (batch.single_reviewer && member.role.leaf_driver_slug().is_some()))
            && !members
                .iter()
                .any(|other| (batch.single_reviewer || other.role == member.role) && other.attempt > member.attempt)
            && let Err(err) = available_drivers_for_review_pool(tx, &[member.requested_driver.as_str()], Some(exec_id))
            && let Some(wait) = err.downcast_ref::<DriverAllocationWait>()
        {
            blocked_waits.push(wait.clone());
        }
    }

    if !in_flight
        && runnable_pending == 0
        && !blocked_waits.is_empty()
        && let Some(plan) = park_batch_for_waits_in_tx(tx, batch, &blocked_exec_ids, &blocked_waits, pending)?
    {
        tracing::info!(
            batch_id = %batch.id,
            phase = %batch.phase,
            status = %batch.status,
            until_epoch_s = plan.until,
            reason = %plan.reason,
            "parked review batch and released pool reservation while reviewer driver unavailable",
        );
        outcome.parked += 1;
    }

    Ok(outcome)
}

fn try_readmit_parked_batch_in_tx(
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    capacity: i64,
    pending: &mut PendingEvents,
) -> Result<bool> {
    // A dated park cancels reviewer executions without an explicit cancel
    // source. Recovery would treat those as dangling and mint Ready
    // replacements, which the park-wake resume path then cannot find.
    if crate::parking::is_parked(tx, &batch.cycle_root_id)? {
        return Ok(false);
    }
    if super::review_driver_recovery::reconcile(tx, batch, pending)? {
        return Ok(true);
    }
    let members = review_batch_members_in(tx, &batch.id)?;
    // A member may have started between parking and the next evaluation (or
    // be a replacement for the member that originally parked the batch).
    // Its live reservation must be restored without a second capacity gate.
    for member in &members {
        if let Some(id) = member.execution_id.as_deref()
            && let Some(exec) = query_execution(tx, id)?
            && matches!(
                exec.status,
                ExecutionStatus::Claimed | ExecutionStatus::Running | ExecutionStatus::WaitingHuman
            )
        {
            clear_batch_park_in_tx(tx, batch, pending)?;
            reconcile_unparked_batch_in_tx(tx, batch, pending)?;
            return Ok(true);
        }
    }
    let Some(root) = query_task(tx, &batch.cycle_root_id)? else {
        return Ok(false);
    };
    if root.deleted_at.is_some() {
        return Ok(false);
    }
    if batch.phase == ReviewBatchPhase::PreMerge {
        if root.status.is_terminal() {
            return Ok(false);
        }
        if !batch.explicit
            && pre_merge_dispatch_hold_on(tx, &batch.cycle_root_id, batch.producing_work_item_id.as_deref())?.is_some()
        {
            return Ok(false);
        }
    }

    let mut ready_members = Vec::new();
    let mut runnable = false;
    let mut waits = Vec::new();

    for member in &members {
        if member.status != ReviewBatchMemberStatus::Pending {
            continue;
        }
        let Some(exec_id) = member.execution_id.as_deref() else {
            continue;
        };
        let Some(exec) = query_execution(tx, exec_id)? else {
            continue;
        };
        if exec.status != ExecutionStatus::Ready || exec.started_at.is_some() {
            continue;
        }
        ready_members.push(exec_id.to_owned());
        match super::review_driver_recovery::resolve(tx, member, exec_id) {
            Ok(_) => {
                crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(tx, exec_id)?;
                runnable = true;
                if let Some(updated) = query_execution(tx, exec_id)?
                    && (updated.dispatch_not_before != exec.dispatch_not_before
                        || updated.dispatch_wait_reason != exec.dispatch_wait_reason)
                {
                    stage_execution_status_changed(pending, &updated);
                }
            }
            Err(err) => {
                waits.push(err.downcast::<DriverAllocationWait>()?);
            }
        }
    }

    if !runnable {
        park_batch_for_waits_in_tx(tx, batch, &ready_members, &waits, pending)?;
        return Ok(false);
    }

    let units_needed = batch_reservation_units(batch);
    if !can_admit_review_batch_for_units_in_tx(tx, batch.phase, units_needed, capacity)? {
        // Keep the reservation released, but stop advertising an obsolete
        // quota reset while a healthy driver waits for pool capacity.
        // Solo light-review fallbacks keep a visible agy identity instead of
        // the generic reservation phrase.
        if batch.single_reviewer
            && let Some(member) = review_batch_members_in(tx, &batch.id)?.into_iter().find(|member| {
                member.requested_driver == "agy"
                    && member
                        .execution_id
                        .as_ref()
                        .is_some_and(|id| ready_members.contains(id))
            })
        {
            let reason = format!(
                "Light review queued with agy ({}); Claude quota fallback; waiting for review-pool reservation",
                member.resolved_model
            );
            tx.execute(
                "UPDATE pr_review_batches SET quota_parked_reason=?2, updated_at=?3 WHERE id=?1 AND quota_parked_reason != ?2",
                params![batch.id, reason, now_string()],
            )?;
            let plan = ParkPlan {
                until: batch
                    .quota_parked_until
                    .unwrap_or_else(boss_engine_utils::epoch_time::now_epoch_secs),
                reason,
                cause: ParkCause::Quota,
            };
            for id in &ready_members {
                stamp_parked_member_in_tx(tx, id, &plan, pending)?;
            }
        } else {
            if batch.quota_parked_reason.as_deref() != Some(RESERVATION_PARK_REASON)
                || batch.quota_parked_until.is_some()
            {
                tx.execute(
                    "UPDATE pr_review_batches SET quota_parked_reason = ?2,
                     quota_parked_until = NULL, updated_at = ?3 WHERE id = ?1",
                    params![batch.id, RESERVATION_PARK_REASON, now_string()],
                )?;
            }
            for id in &ready_members {
                stamp_reservation_wait_in_tx(tx, id, pending)?;
            }
        }
        return Ok(false);
    }

    clear_batch_park_in_tx(tx, batch, pending)?;
    tracing::info!(batch_id = %batch.id, units_needed, "re-admitted parked review batch after reviewer driver recovered");
    Ok(true)
}

fn clear_batch_park_in_tx(tx: &Transaction<'_>, batch: &ReviewBatch, pending: &mut PendingEvents) -> Result<()> {
    tx.execute(
        "UPDATE pr_review_batches
         SET quota_parked_reason = NULL,
             quota_parked_until = NULL,
             updated_at = ?2
         WHERE id = ?1",
        params![batch.id, now_string()],
    )?;
    tx.execute(
        "UPDATE work_executions SET dispatch_not_before = NULL,
         dispatch_not_before_source = NULL, dispatch_wait_reason = NULL
         WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
           AND status IN ('claimed', 'running', 'waiting_human')
           AND dispatch_not_before_source IN (?2, ?3)",
        params![
            batch.id,
            DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
        ],
    )?;
    tx.execute(
        "UPDATE work_executions
         SET dispatch_not_before = NULL,
             dispatch_not_before_source = NULL,
             dispatch_wait_reason = NULL,
             dispatch_wait_since = NULL,
             dispatch_wait_blocker_id = NULL
         WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
           AND status = 'ready'
           AND (dispatch_wait_reason IN (?2, ?3)
                OR dispatch_not_before_source IN (?4, ?5))",
        params![
            batch.id,
            DISPATCH_WAIT_REASON_REVIEW_RESERVATION,
            DISPATCH_WAIT_REASON_UNCLASSIFIED,
            DISPATCH_WAIT_REASON_DRIVER_QUOTA,
            DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
        ],
    )?;
    for member in review_batch_members_in(tx, &batch.id)? {
        if let Some(id) = member.execution_id.as_deref()
            && let Some(exec) = query_execution(tx, id)?
            && matches!(
                exec.status,
                ExecutionStatus::Ready
                    | ExecutionStatus::Claimed
                    | ExecutionStatus::Running
                    | ExecutionStatus::WaitingHuman
            )
        {
            stage_execution_status_changed(pending, &exec);
        }
    }
    Ok(())
}

/// Clear recovered quota holds on ready guides and legacy reviews. With
/// the quota hold kill switch off, quota snapshots no longer hold them.
fn clear_stale_non_batch_review_quota_holds_in_tx(tx: &Transaction<'_>, pending: &mut PendingEvents) -> Result<usize> {
    let rows: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT we.id, we.kind
             FROM work_executions we
             WHERE we.status = 'ready'
               AND we.dispatch_not_before_source IN (?1, ?2)
               AND we.kind IN ('pr_review', 'pr_review_guide')
               AND NOT EXISTS (
                   SELECT 1 FROM pr_review_batch_members m WHERE m.execution_id = we.id
               )",
        )?;
        stmt.query_map(
            [
                DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut unblocked = 0usize;
    for (exec_id, kind_raw) in rows {
        let driver = if kind_raw == ExecutionKind::PrReviewGuide.as_str() {
            boss_engine_storage_values::pool_policy::REVIEW_GUIDE_DRIVER
        } else {
            boss_engine_storage_values::pool_policy::pool_driver_slug_for_execution_kind(&ExecutionKind::PrReview)
                .unwrap_or("claude")
        };
        if available_drivers_for_review_pool(tx, &[driver], Some(&exec_id)).is_ok() {
            tx.execute(
                "UPDATE work_executions
                 SET dispatch_not_before = NULL,
                     dispatch_not_before_source = NULL,
                     dispatch_wait_reason = NULL
                 WHERE id = ?1 AND status = 'ready' AND dispatch_not_before_source IN (?2, ?3)",
                params![
                    exec_id,
                    DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                    DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION
                ],
            )?;
            let _ = crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(tx, &exec_id);
            if let Some(updated) = query_execution(tx, &exec_id)? {
                stage_execution_status_changed(pending, &updated);
            }
            unblocked += 1;
        }
    }
    Ok(unblocked)
}

/// Reconcile every live review batch (`collecting`/`supervising`) and any
/// non-batch review executions against current driver availability:
/// 1. Unparked batches: clear recovered holds or park batches whose remaining
///    members are unavailable (releasing their pool reservations).
/// 2. Non-batch review executions (`pr_review_guide` / legacy `pr_review`):
///    clear recovered holds.
/// 3. Parked batches: re-admit (pre-merge first, oldest first) once their
///    driver recovers and pool reservation capacity allows.
pub(crate) fn reconcile_review_batches_for_quota_in_tx(
    tx: &Transaction<'_>,
    review_pool_size: usize,
    pending: &mut PendingEvents,
) -> Result<ReviewBatchQuotaReconcileOutcome> {
    let mut total = ReviewBatchQuotaReconcileOutcome::default();

    let unparked: Vec<ReviewBatch> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT {REVIEW_BATCH_COLUMNS}
             FROM pr_review_batches
             WHERE status IN ('collecting', 'supervising')
               AND quota_parked_reason IS NULL
             ORDER BY created_at ASC, id ASC"
        ))?;
        stmt.query_map([], map_review_batch)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for batch in &unparked {
        let step = reconcile_unparked_batch_in_tx(tx, batch, pending)?;
        total.unblocked += step.unblocked;
        total.parked += step.parked;
    }

    total.unblocked += clear_stale_non_batch_review_quota_holds_in_tx(tx, pending)?;

    let parked: Vec<ReviewBatch> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT {REVIEW_BATCH_COLUMNS}
             FROM pr_review_batches
             WHERE status IN ('collecting', 'supervising')
               AND quota_parked_reason IS NOT NULL
             ORDER BY CASE phase WHEN 'pre_merge' THEN 0 ELSE 1 END ASC, created_at ASC, id ASC"
        ))?;
        stmt.query_map([], map_review_batch)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let capacity = reservation_capacity(review_pool_size);
    for batch in &parked {
        if try_readmit_parked_batch_in_tx(tx, batch, capacity, pending)? {
            total.readmitted += 1;
        }
    }

    Ok(total)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Re-evaluate an existing batch on explicit review start. Reuse its
    /// members and reports, and retain current driver and capacity gates.
    pub fn reevaluate_review_batch_for_pool(&self, batch_id: &str, review_pool_size: usize) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let batch = review_batch_by_id_in(&tx, batch_id)?
            .ok_or_else(|| anyhow::anyhow!("review batch {batch_id} not found"))?;
        let mut pending = PendingEvents::new();
        if matches!(
            batch.status,
            ReviewBatchStatus::Collecting | ReviewBatchStatus::Supervising
        ) {
            if batch.quota_parked_reason.is_some() {
                try_readmit_parked_batch_in_tx(&tx, &batch, reservation_capacity(review_pool_size), &mut pending)?;
            } else {
                reconcile_unparked_batch_in_tx(&tx, &batch, &mut pending)?;
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Reconcile live review batches against current driver availability using
    /// this handle's configured review-pool size.
    pub fn reconcile_review_batches_for_quota(&self) -> Result<ReviewBatchQuotaReconcileOutcome> {
        self.reconcile_review_batches_for_quota_for_pool(self.review_pool_size)
    }

    /// Like [`Self::reconcile_review_batches_for_quota`], using an explicit
    /// `review_pool_size` for parked-batch re-admission capacity checks.
    pub fn reconcile_review_batches_for_quota_for_pool(
        &self,
        review_pool_size: usize,
    ) -> Result<ReviewBatchQuotaReconcileOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let outcome = reconcile_review_batches_for_quota_in_tx(&tx, review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(outcome)
    }

    /// Whether `error_text` for `driver` is a hard spawn/run-time driver
    /// refusal on a bound review-batch member execution (pure check with no
    /// DB mutation, so callers can tear down workspaces before parking).
    pub fn is_review_member_hard_driver_refusal(
        &self,
        execution_id: &str,
        driver: &str,
        error_text: &str,
        now_epoch_s: i64,
    ) -> Result<bool> {
        if boss_engine_driver::classify_hard_driver_refusal(driver, error_text, now_epoch_s).is_none() {
            return Ok(false);
        }
        Ok(self.review_batch_member_for_execution(execution_id)?.is_some())
    }

    /// Like [`Self::record_review_driver_refusal_and_park`], first classifying
    /// `error_text` for `driver` and returning `Ok(None)` when `error_text` is
    /// not a hard driver refusal (hard rate limit, auth failure, or credits
    /// exhausted) or `execution_id` is not a review-batch member.
    pub fn park_review_batch_if_hard_driver_refusal(
        &self,
        execution_id: &str,
        driver: &str,
        error_text: &str,
        now_epoch_s: i64,
    ) -> Result<Option<ReviewBatchQuotaReconcileOutcome>> {
        let Some(refusal) = boss_engine_driver::classify_hard_driver_refusal(driver, error_text, now_epoch_s) else {
            return Ok(None);
        };
        if self.review_batch_member_for_execution(execution_id)?.is_none() {
            return Ok(None);
        }
        self.record_review_driver_refusal_and_park(execution_id, driver, &refusal, now_epoch_s)
            .map(Some)
    }

    /// Record a hard spawn/run-time refusal reported directly by a review
    /// member's driver (hard rate limit, auth failure, or credits exhausted).
    /// Closes the unstarted/failed run, returns the execution to `ready` and
    /// the member to `pending` (without burning retries or failing the batch),
    /// and reconciles live batches so any batch that cannot make progress
    /// immediately parks and releases its review-pool reservation.
    pub fn record_review_driver_refusal_and_park(
        &self,
        execution_id: &str,
        driver: &str,
        refusal: &HardDriverRefusal,
        now_epoch_s: i64,
    ) -> Result<ReviewBatchQuotaReconcileOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let until = record_hard_driver_refusal_in(&tx, driver, execution_id, refusal, now_epoch_s)?;
        let mut driver_reasons = BTreeMap::new();
        driver_reasons.insert(driver.to_owned(), refusal.reason.clone());
        let label = format_reviewer_driver_park_reason(&driver_reasons, ParkCause::Quota);
        let now = now_string();

        tx.execute(
            "UPDATE work_runs
             SET status = 'cancelled', finished_at = ?2, error_text = ?3
             WHERE execution_id = ?1 AND finished_at IS NULL",
            params![execution_id, now, label],
        )?;
        tx.execute(
            "UPDATE work_executions
             SET status = 'ready',
                 started_at = NULL,
                 finished_at = NULL,
                 cube_lease_id = NULL,
                 cube_workspace_id = NULL,
                 workspace_path = NULL,
                 last_error = ?2,
                 dispatch_not_before = ?3,
                 dispatch_not_before_source = ?4,
                 dispatch_wait_reason = ?5
             WHERE id = ?1",
            params![
                execution_id,
                refusal.reason,
                until.to_string(),
                DISPATCH_WAIT_REASON_DRIVER_QUOTA,
                label,
            ],
        )?;
        tx.execute(
            "UPDATE pr_review_batch_members
             SET status = 'pending', terminal_at = NULL, updated_at = ?2
             WHERE execution_id = ?1 AND status != 'reported'",
            params![execution_id, now],
        )?;
        if let Some(updated) = query_execution(&tx, execution_id)? {
            stage_execution_status_changed(&mut pending, &updated);
        }

        let outcome = reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(outcome)
    }
}
