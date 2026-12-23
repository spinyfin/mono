//! One-member pre-merge review batch support (`single_reviewer = 1`).
//!
//! Used by repeat pre-merge rounds (e.g. Light-tier delta re-reviews) that run
//! one reviewer at the shared Solo defaults (`review_role_defaults`) with no
//! consolidating supervisor, while keeping the batch's whole-PR
//! `ReviewClassification` intact for post-merge eligibility and sharing the
//! full batch verdict-application pipeline (cycle counting, stale-head guard,
//! duplicate-head guard, deletion tripwire, revision-hold settlement, and
//! structured verdict storage).
//!
//! This module also owns the review pool's weighted reservation accounting
//! (the reserved-unit counts and admission checks), because a single-reviewer
//! batch weighs less than a multi-leaf one.

use anyhow::{Result, anyhow};
use boss_engine_effort::{ReviewSpawnRole, review_role_defaults};
use boss_protocol::{ReviewBatch, ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase};
use rusqlite::{Connection, Transaction, params};

use crate::PendingEvents;
use crate::review_batches::{
    POST_MERGE_BATCH_RESERVATION_UNITS, PRE_MERGE_BATCH_RESERVATION_UNITS, ReviewBatchMemberCreateInput,
    ReviewBatchQuorumOutcome, fail_review_batch_with_attention, member_attempt_is_settled,
};

/// Reservation weight of one non-terminal single-reviewer pre-merge batch: one
/// reviewer slot, with no second leaf or supervisor.
pub const SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS: i64 = 1;

pub(crate) const REVIEW_BATCH_SINGLE_REVIEWER_MIGRATION_ID: &str = "20261127_2200_review_batch_single_reviewer";

/// Add `pr_review_batches.single_reviewer` (default 0 for multi-leaf batches)
/// and `pr_review_batches.delta_rereview_arm` (NULL when not enrolled).
pub(crate) fn migrate_review_batch_single_reviewer(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "pr_review_batches", "single_reviewer")? {
        conn.execute_batch("ALTER TABLE pr_review_batches ADD COLUMN single_reviewer INTEGER NOT NULL DEFAULT 0")?;
    }
    if !crate::schema_init::table_has_column(conn, "pr_review_batches", "delta_rereview_arm")? {
        conn.execute_batch("ALTER TABLE pr_review_batches ADD COLUMN delta_rereview_arm TEXT")?;
    }
    Ok(())
}

/// Count non-terminal (reservation-holding) batches of `phase` whose cycle
/// root is still a live work item. `completed` and `failed` are the only
/// statuses that release a batch's reservation — `collecting`,
/// `supervising`, and `applying` all still hold it, matching "from creation
/// through supervisor completion". Batches whose cycle root is deleted or
/// already terminal (`done`/`archived`) do not hold a reservation: nothing
/// can settle them through the quorum path, so counting them would
/// permanently deny pre-merge review to every other product.
///
/// Known gap: post-merge batches effectively never count here. The merge
/// poller creates a post-merge batch in the same pass that marks its root
/// `done`, so the done/archived root filter excludes them. Consequences:
/// post-merge reviewers occupy physical review slots without a reservation,
/// and the post-merge half of the `review_pool.reserved_units` gauge reads 0.
/// A fix would exempt `phase = 'post_merge'` from the root-status filter,
/// mirroring the post-merge carve-out in `reap_inert_review_batches`.
pub(crate) fn reserved_batch_count_in_tx(tx: &Transaction<'_>, phase: ReviewBatchPhase) -> Result<i64> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*)
         FROM pr_review_batches b
         JOIN tasks t ON t.id = b.cycle_root_id
         WHERE b.phase = ?1
           AND b.status NOT IN ('completed', 'failed')
           AND b.quota_parked_reason IS NULL
           AND t.deleted_at IS NULL
           AND t.status NOT IN ('done', 'archived')",
        params![phase.as_str()],
        |row| row.get(0),
    )?;
    Ok(count)
}

/// Floors capacity at [`PRE_MERGE_BATCH_RESERVATION_UNITS`] so a pre-merge
/// batch can always be admitted on an empty pool: a configured
/// `BOSS_REVIEW_POOL_SIZE` below the reservation weight of a single batch
/// would otherwise make `can_admit_review_batch_in_tx`'s pre-merge check
/// permanently false, deferring every PR's review forever.
pub(crate) fn reservation_capacity(review_pool_size: usize) -> i64 {
    review_pool_size.clamp(
        PRE_MERGE_BATCH_RESERVATION_UNITS as usize,
        boss_engine_storage_values::pool_policy::MAX_REVIEW_POOL_SIZE,
    ) as i64
}

/// Sum reserved review-pool units across live pre-merge batches: 1 unit for a
/// single-reviewer batch and `PRE_MERGE_BATCH_RESERVATION_UNITS` for a
/// multi-leaf batch.
pub(crate) fn reserved_pre_merge_units_in_tx(tx: &Transaction<'_>) -> Result<i64> {
    let units: i64 = tx.query_row(
        "SELECT COALESCE(SUM(CASE WHEN b.single_reviewer != 0 THEN ?1 ELSE ?2 END), 0)
         FROM pr_review_batches b
         JOIN tasks t ON t.id = b.cycle_root_id
         WHERE b.phase = 'pre_merge'
           AND b.status NOT IN ('completed', 'failed')
           AND b.quota_parked_reason IS NULL
           AND t.deleted_at IS NULL
           AND t.status NOT IN ('done', 'archived')",
        params![
            SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS,
            PRE_MERGE_BATCH_RESERVATION_UNITS
        ],
        |row| row.get(0),
    )?;
    Ok(units)
}

/// Whether one more non-terminal batch of `phase` can be admitted into the
/// review pool's weighted reservation accounting right now.
///
/// `reservation_capacity` is the live configured review-pool size (clamped
/// to [`boss_engine_storage_values::pool_policy::MAX_REVIEW_POOL_SIZE`]), not the compile-time
/// hard cap: a smaller `BOSS_REVIEW_POOL_SIZE` must not oversubscribe the
/// physical slots the reservation scheme exists to protect.
///
/// Pre-merge admission is checked against pre-merge reservations alone,
/// which is what gives pre-merge work priority over post-merge safety-net
/// work: a pre-merge batch is admitted whenever
/// `pre_merge_units + units_needed <= reservation_capacity`,
/// regardless of how many post-merge units are currently reserved.
/// Post-merge admission is checked against BOTH reservations, so a
/// safety-net batch only starts when genuinely spare capacity remains after
/// every open pre-merge batch's block. A multi-leaf pre-merge batch weighs
/// [`PRE_MERGE_BATCH_RESERVATION_UNITS`]; a single-reviewer one weighs
/// [`SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS`].
///
/// This is static, conservative admission accounting, not a live count of
/// claimed physical worker-pool slots: a batch keeps its reservation for its
/// whole lifetime (through supervisor completion), even while some of its
/// member executions are still queued behind a busy pool. See
/// docs/designs/multi-agent-code-review.md, "Expand the static review pool
/// to 16 slots".
pub fn can_admit_review_batch_in_tx(
    tx: &Transaction<'_>,
    phase: ReviewBatchPhase,
    reservation_capacity: i64,
) -> Result<bool> {
    let units = match phase {
        ReviewBatchPhase::PreMerge => PRE_MERGE_BATCH_RESERVATION_UNITS,
        ReviewBatchPhase::PostMerge => POST_MERGE_BATCH_RESERVATION_UNITS,
    };
    can_admit_review_batch_for_units_in_tx(tx, phase, units, reservation_capacity)
}

/// [`can_admit_review_batch_in_tx`] with an explicit weight for the batch
/// being admitted.
pub(crate) fn can_admit_review_batch_for_units_in_tx(
    tx: &Transaction<'_>,
    phase: ReviewBatchPhase,
    units_needed: i64,
    reservation_capacity: i64,
) -> Result<bool> {
    let pre_merge_units = reserved_pre_merge_units_in_tx(tx)?;
    match phase {
        ReviewBatchPhase::PreMerge => Ok(pre_merge_units + units_needed <= reservation_capacity),
        ReviewBatchPhase::PostMerge => {
            let post_merge_units =
                reserved_batch_count_in_tx(tx, ReviewBatchPhase::PostMerge)? * POST_MERGE_BATCH_RESERVATION_UNITS;
            Ok(pre_merge_units + post_merge_units + units_needed <= reservation_capacity)
        }
    }
}

/// Build the sole `ClaudeReviewer` member for a one-member Light-tier
/// pre-merge batch. Deliberately uses the shared Solo row
/// ([`review_role_defaults`]) regardless of the batch's whole-PR
/// `classification.profile` so the batch row retains the PR's real
/// classification for post-merge eligibility while this repeat reviewer
/// runs at the Solo Fast/Medium defaults.
pub(crate) fn solo_pre_merge_member_input(
    registry: &boss_engine_driver::DriverRegistry,
    execution_id: String,
) -> Result<ReviewBatchMemberCreateInput> {
    let driver = "claude";
    let driver_descriptor = registry
        .get(driver)
        .ok_or_else(|| anyhow::anyhow!("review batch driver {driver:?} is not registered"))?
        .descriptor();
    let defaults = review_role_defaults(ReviewSpawnRole::Solo);
    let model_tier = defaults
        .model_tier
        .ok_or_else(|| anyhow!("solo role defines a review model tier"))?;
    let effort = defaults
        .fixed_effort
        .ok_or_else(|| anyhow!("solo role defines a fixed effort"))?;
    Ok(ReviewBatchMemberCreateInput::builder()
        .attempt(1)
        .provider_effort(effort.as_str())
        .requested_driver(driver)
        .resolved_model((driver_descriptor.model_menu.review_model_for_tier)(model_tier))
        .role(ReviewBatchMemberRole::ClaudeReviewer)
        .status(ReviewBatchMemberStatus::Pending)
        .execution_id(execution_id)
        .build())
}

/// Advance a `collecting` single-reviewer pre-merge batch straight to
/// `applying` when its sole reviewer reports its verdict, or to
/// `failed` when its retry is exhausted. No supervisor is ever dispatched.
pub(crate) fn try_advance_solo_pre_merge_quorum_in_tx(
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    members: &[ReviewBatchMember],
    now: &str,
    pending: &mut PendingEvents,
) -> Result<ReviewBatchQuorumOutcome> {
    match members
        .iter()
        .filter(|member| member.role.leaf_driver_slug().is_some())
        .max_by_key(|member| member.attempt)
    {
        Some(member) if member.status == ReviewBatchMemberStatus::Reported => {
            let proposal_id = member.report_proposal_id.clone().ok_or_else(|| {
                anyhow::anyhow!("reported single-reviewer pre-merge member is missing its report_proposal_id")
            })?;
            tx.execute(
                "UPDATE pr_review_batches
                 SET status = 'applying', updated_at = ?2, final_verdict_proposal_id = ?3
                 WHERE id = ?1",
                params![batch.id, now, proposal_id],
            )?;
            Ok(ReviewBatchQuorumOutcome::Applying)
        }
        Some(member) if member_attempt_is_settled(member) => {
            fail_review_batch_with_attention(
                pending,
                tx,
                batch,
                now,
                "Automated reviewer: repeat review did not produce a verdict",
                format!(
                    "The single-reviewer repeat pass for {} (batch `{}`) exhausted its one retry \
                     without submitting a review verdict.",
                    batch.pr_url, batch.id,
                ),
                boss_activity_ledger::ReviewFailure::Genuine,
            )?;
            Ok(ReviewBatchQuorumOutcome::InsufficientQuorum)
        }
        _ => Ok(ReviewBatchQuorumOutcome::NoOp),
    }
}
