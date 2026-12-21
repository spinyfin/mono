//! Durable review-batch persistence.
//!
//! This module owns immutable batch/member creation and read APIs, plus the
//! persisted-membership quorum state machine ([`try_advance_review_batch_quorum_in_tx`])
//! that decides when enough leaf reviewers have settled to dispatch the
//! consolidating supervisor, or to give up on the batch. It deliberately does
//! not apply a supervisor's verdict; that is
//! [`crate::review_verdict_apply`]'s job after
//! [`crate::proposal_apply::apply_review_verdict`] stages it.

use std::str::FromStr;

use anyhow::{Result, bail};
use boss_protocol::{
    CreateAttentionItemInput, DeltaRereviewBatchArm, ExecutionKind, ExecutionStatus, ReviewBatch, ReviewBatchMember,
    ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewBatchStatus, ReviewClassification,
    ReviewDrivers,
};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::{
    CreateExecutionInput, DeadPrReviewCandidate, PendingEvents, WorkDb, WorkExecution, commit_and_publish,
    existing_nonterminal_pr_review_execution, insert_execution, next_id, now_string, query_execution,
    stage_execution_terminal,
};

/// Inputs used to freeze an immutable review target before any member starts.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewBatchCreateInput {
    pub cycle_root_id: String,
    pub base_sha: String,
    pub classification: ReviewClassification,
    pub phase: ReviewBatchPhase,
    pub pr_number: i64,
    pub pr_url: String,
    pub target_sha: String,
    pub merge_sha: Option<String>,
    /// The originating task id, when it differs from `cycle_root_id`: the
    /// revision whose push is being reviewed. Persisted on the batch as
    /// `producing_work_item_id`. Admission uses it to
    ///
    /// - resolve dispatch focus against the revision as well as the root
    ///   (see [`pre_merge_dispatch_hold_on`]);
    /// - record the head the held revision is waiting on, so the batch that
    ///   settles that head can release it (see
    ///   [`record_awaited_review_head_in_tx`]); and
    /// - let the already-reviewed check also see a legacy single-reviewer
    ///   verdict keyed directly by the task (from historical rows written
    ///   before batch admission existed, or before this task's chain had a
    ///   batch of its own).
    pub legacy_task_id: Option<String>,
    /// Dispatch a single Light-tier reviewer with no supervisor.
    /// `classification` still stores the PR's whole-PR profile.
    #[builder(default)]
    pub single_reviewer_light: bool,
    /// Historical admission-time arm, preserved only when explicitly supplied.
    /// New admissions leave it unset now that delta re-review is permanent.
    pub delta_rereview_arm: Option<DeltaRereviewBatchArm>,
}

/// Inputs for one role-specific member attempt in a new review batch.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewBatchMemberCreateInput {
    pub attempt: i64,
    pub provider_effort: String,
    pub requested_driver: String,
    pub resolved_model: String,
    pub role: ReviewBatchMemberRole,
    pub status: ReviewBatchMemberStatus,
    pub execution_id: Option<String>,
}

/// Result of atomically dispatching the leaf reviewers for one immutable PR
/// target. A legacy execution is returned rather than replaced so a flag flip
/// cannot make old- and batch-mode finalizers compete for the same review.
#[derive(Debug)]
pub enum ReviewBatchDispatch {
    Created {
        batch: ReviewBatch,
        executions: Vec<WorkExecution>,
    },
    ExistingBatch {
        batch: ReviewBatch,
        executions: Vec<WorkExecution>,
    },
    LegacyExecution(Box<WorkExecution>),
    /// The review pool's weighted reservation accounting (see
    /// [`can_admit_review_batch_in_tx`]) has no room for a new batch of this
    /// target's phase right now, or dispatch focus / an all-spawns pause is
    /// holding the root so a reservation would never be used. No batch and
    /// no member executions were created — the caller must not treat this as
    /// a failure to retry with backoff. The producing task is held in
    /// PendingReview, and the merge poller's deferred-admission sweep
    /// (`list_tasks_awaiting_pre_merge_review_admission`) retries
    /// `create_pre_merge_review_batch` once a reservation is free and this
    /// root is allowed to dispatch.
    AdmissionDeferred,
    /// The target sha already has a durable, informative `pr_review`
    /// verdict (from a batch leaf or a legacy single reviewer) recorded
    /// against the producing task or its cycle root, or completion settled
    /// that head as skipped. No batch and no member executions were created —
    /// the caller must advance the task straight to `in_review` instead of
    /// dispatching another reviewer pass, or a settled review or skip gets
    /// silently re-reviewed. See `enqueue_review_batch`'s already-reviewed
    /// check. An explicit start still mints.
    AlreadyReviewed,
}

pub use boss_engine_storage_values::attention_kinds::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND;

pub use boss_engine_storage_values::attention_kinds::PR_REVIEW_BATCH_STALE_ATTENTION_KIND;

pub use boss_engine_storage_values::attention_kinds::PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND;

/// Staleness bound for reaping a wedged non-terminal review batch,
/// matching the merge poller's stalled-reviewer cutoff.
pub const REVIEW_BATCH_STALE_SECS: u64 = 10 * 60;

/// Highest pre-merge batch `generation` the engine will mint for one target
/// SHA on its own. Generation 1 is the ordinary batch; generation 2 is the
/// single automatic re-mint a `failed` generation earns when it produced no
/// consolidated verdict (reaped inert, every leaf attempt died, or too few
/// leaves reported for a supervisor to run) — i.e. when nothing settled
/// that head. A second failure of the same kind leaves the head "Not
/// reviewed" with its attention standing rather than looping reviewers at
/// it. Explicit (`bossctl review start`) generations are not bounded by
/// this.
pub const MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS: i64 = 2;

use crate::review_recovery_eligibility::failed_batch_is_remintable_in;

pub(crate) fn has_live_pre_merge_review_batch_in(conn: &Connection, cycle_root_id: &str) -> Result<bool> {
    let found: Option<()> = conn
        .query_row(
            "SELECT 1 FROM pr_review_batches
                 WHERE cycle_root_id = ?1 AND phase = 'pre_merge'
                   AND status NOT IN ('completed', 'failed')
                 LIMIT 1",
            params![cycle_root_id],
            |_| Ok(()),
        )
        .optional()?;
    Ok(found.is_some())
}

/// SQL boolean: a pre-merge review batch of `cycle_root_expr` owns review
/// recovery, so a memberless legacy reviewer must not be re-fired. The newest
/// batch owns it unless it completed; a failed newest batch keeps ownership
/// too (legacy recovery must not circumvent the batch retry limits). When the
/// newest completed, any older batch that is still non-terminal owns it.
pub(crate) fn pre_merge_batch_owns_review_recovery_sql(cycle_root_expr: &str) -> String {
    format!(
        "(EXISTS (
            SELECT 1 FROM pr_review_batches newest
            WHERE newest.id = (
                SELECT latest.id FROM pr_review_batches latest
                WHERE latest.cycle_root_id = {cycle_root_expr} AND latest.phase = 'pre_merge'
                ORDER BY latest.created_at DESC, latest.generation DESC, latest.id DESC
                LIMIT 1
            )
            AND newest.status != 'completed'
         )
         OR EXISTS (
            SELECT 1 FROM pr_review_batches older
            WHERE older.cycle_root_id = {cycle_root_expr} AND older.phase = 'pre_merge'
              AND older.status NOT IN ('completed', 'failed')
              AND older.id != (
                  SELECT latest.id FROM pr_review_batches latest
                  WHERE latest.cycle_root_id = {cycle_root_expr} AND latest.phase = 'pre_merge'
                  ORDER BY latest.created_at DESC, latest.generation DESC, latest.id DESC
                  LIMIT 1
              )
         ))"
    )
}

pub(crate) use crate::review_recovery_eligibility::pre_merge_review_needs_readmission_sql;

/// Grace window for [`file_reported_live_review_batch_member_attentions`]'s
/// reporting-member exemption: any member (leaf or supervisor) that just
/// reported its verdict is `reported` + live for the brief span between its
/// member row committing (which moves the batch to `applying`) and
/// `finalize_accepted_review_batch_member` reaping its pane — a normal,
/// self-resolving window, not the invariant violation the alarm exists to
/// catch. A member still `reported` and live past this many seconds is no
/// longer that window; it is indistinguishable from the stuck-member case
/// the alarm has always covered.
pub const REVIEW_BATCH_REPORTED_MEMBER_GRACE_SECS: u64 = 120;

/// Reservation weight for up to three leaf reviewers plus the supervisor.
/// New batches use two leaves; the extra unit covers in-flight legacy
/// three-leaf batches. Held as one block from batch creation through supervisor
/// completion so a later batch's leaves can never occupy the slot this
/// batch's own supervisor will need. See docs/designs/multi-agent-code-review.md,
/// "Expand the static review pool to 16 slots".
pub const PRE_MERGE_BATCH_RESERVATION_UNITS: i64 = 4;

/// Reservation weight of one non-terminal post-merge batch: a single
/// safety-net reviewer against the already-landed tree.
pub(crate) const POST_MERGE_BATCH_RESERVATION_UNITS: i64 = 1;

pub use crate::review_batch_solo::can_admit_review_batch_in_tx;
use crate::review_batch_solo::{
    can_admit_review_batch_for_units_in_tx, reservation_capacity, reserved_batch_count_in_tx,
};

fn conversion_error(index: usize, error: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
}

fn parse_discriminator<T>(row: &Row<'_>, index: usize) -> rusqlite::Result<T>
where
    T: FromStr<Err = String>,
{
    let value: String = row.get(index)?;
    value
        .parse()
        .map_err(|error: String| conversion_error(index, std::io::Error::new(std::io::ErrorKind::InvalidData, error)))
}

fn parse_optional_discriminator<T>(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<T>>
where
    T: FromStr<Err = String>,
{
    let value: Option<String> = row.get(index)?;
    value
        .map(|raw| {
            raw.parse().map_err(|error: String| {
                conversion_error(index, std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            })
        })
        .transpose()
}

fn parse_classification(row: &Row<'_>, index: usize) -> rusqlite::Result<ReviewClassification> {
    let value: String = row.get(index)?;
    serde_json::from_str(&value).map_err(|error| conversion_error(index, error))
}

pub(crate) const REVIEW_BATCH_COLUMNS: &str = "id, cycle_root_id, base_sha, classification_json, created_at, \
     phase, pr_number, pr_url, status, target_sha, updated_at, \
     completed_at, final_verdict_proposal_id, merge_sha, generation, explicit, \
     producing_work_item_id, single_reviewer, delta_rereview_arm, \
     quota_parked_reason, quota_parked_until";

pub(crate) fn map_review_batch(row: &Row<'_>) -> rusqlite::Result<ReviewBatch> {
    Ok(ReviewBatch {
        id: row.get(0)?,
        generation: row.get(14)?,
        cycle_root_id: row.get(1)?,
        base_sha: row.get(2)?,
        classification: parse_classification(row, 3)?,
        created_at: row.get(4)?,
        phase: parse_discriminator(row, 5)?,
        pr_number: row.get(6)?,
        pr_url: row.get(7)?,
        status: parse_discriminator(row, 8)?,
        target_sha: row.get(9)?,
        updated_at: row.get(10)?,
        completed_at: row.get(11)?,
        final_verdict_proposal_id: row.get(12)?,
        merge_sha: row.get(13)?,
        explicit: row.get(15)?,
        producing_work_item_id: row.get(16)?,
        single_reviewer: row.get(17)?,
        delta_rereview_arm: parse_optional_discriminator(row, 18)?,
        quota_parked_reason: row.get(19)?,
        quota_parked_until: row.get(20)?,
    })
}

pub(crate) fn map_review_batch_member(row: &Row<'_>) -> rusqlite::Result<ReviewBatchMember> {
    Ok(ReviewBatchMember {
        id: row.get(0)?,
        batch_id: row.get(1)?,
        attempt: row.get(2)?,
        created_at: row.get(3)?,
        provider_effort: row.get(4)?,
        requested_driver: row.get(5)?,
        resolved_model: row.get(6)?,
        role: parse_discriminator(row, 7)?,
        status: parse_discriminator(row, 8)?,
        updated_at: row.get(9)?,
        execution_id: row.get(10)?,
        report_proposal_id: row.get(11)?,
        terminal_at: row.get(12)?,
    })
}

/// Look up the persisted batch member that owns an execution.
pub(crate) fn member_for_execution_in(
    conn: &rusqlite::Connection,
    execution_id: &str,
) -> Result<Option<ReviewBatchMember>> {
    conn.prepare_cached(
        "SELECT id, batch_id, attempt, created_at, provider_effort,
                requested_driver, resolved_model, role, status, updated_at,
                execution_id, report_proposal_id, terminal_at
         FROM pr_review_batch_members
         WHERE execution_id = ?1",
    )?
    .query_row(params![execution_id], map_review_batch_member)
    .optional()
    .map_err(Into::into)
}

fn member_role_is_valid_for_phase(phase: ReviewBatchPhase, role: ReviewBatchMemberRole) -> bool {
    match phase {
        ReviewBatchPhase::PreMerge => matches!(
            role,
            ReviewBatchMemberRole::AgyReviewer
                | ReviewBatchMemberRole::ClaudeReviewer
                | ReviewBatchMemberRole::CodexReviewer
                | ReviewBatchMemberRole::GrokReviewer
                | ReviewBatchMemberRole::Supervisor
        ),
        ReviewBatchPhase::PostMerge => matches!(role, ReviewBatchMemberRole::PostMergeReviewer),
    }
}

fn validate_member_input(phase: ReviewBatchPhase, member: &ReviewBatchMemberCreateInput) -> Result<()> {
    if member.attempt < 1 {
        bail!("review batch member attempts start at one");
    }
    if !member_role_is_valid_for_phase(phase, member.role) {
        bail!("review member role {} is invalid for {} batch", member.role, phase);
    }
    if member.requested_driver.is_empty() || member.resolved_model.is_empty() || member.provider_effort.is_empty() {
        bail!("review batch member driver, model, and effort must be non-empty");
    }
    Ok(())
}

fn leaf_reviewer_role(role: ReviewBatchMemberRole) -> bool {
    matches!(
        role,
        ReviewBatchMemberRole::AgyReviewer
            | ReviewBatchMemberRole::ClaudeReviewer
            | ReviewBatchMemberRole::CodexReviewer
            | ReviewBatchMemberRole::GrokReviewer
    )
}

/// Resolve one member's driver/model policy and build its create input.
/// Shared by [`leaf_member_inputs`] (two leaf members at batch creation)
/// and [`try_advance_review_batch_quorum_in_tx`] (the single supervisor
/// member, added later once the leaves have settled) so the
/// registry-lookup-then-resolve-tier sequence lives in exactly one place.
fn resolve_member_input(
    registry: &boss_engine_driver::DriverRegistry,
    driver: &str,
    role: ReviewBatchMemberRole,
    classification: &ReviewClassification,
    execution_id: String,
) -> Result<ReviewBatchMemberCreateInput> {
    let driver_descriptor = registry
        .get(driver)
        .ok_or_else(|| anyhow::anyhow!("review batch driver {driver:?} is not registered"))?
        .descriptor();
    Ok(ReviewBatchMemberCreateInput::builder()
        .attempt(1)
        .provider_effort("medium")
        .requested_driver(driver)
        .resolved_model((driver_descriptor.model_menu.review_model_for_tier)(
            classification.profile.model_tier(),
        ))
        .role(role)
        .status(ReviewBatchMemberStatus::Pending)
        .execution_id(execution_id)
        .build())
}

/// Build the two leaf members from the persisted reviewer pair. The pair is
/// independent of the reviewed row's driver and model: a Codex-authored PR
/// still gets whatever two reviewers are configured, including another Codex
/// leaf. Running batches keep the members written at dispatch.
fn leaf_member_inputs(
    classification: &ReviewClassification,
    execution_ids: &[String],
    pair: &ReviewDrivers,
) -> Result<Vec<ReviewBatchMemberCreateInput>> {
    if execution_ids.len() != pair.drivers.len() {
        bail!(
            "review batch dispatch requires exactly {} leaf execution ids",
            pair.drivers.len()
        );
    }
    let registry = boss_engine_driver::DriverRegistry::default();
    pair.drivers
        .iter()
        .zip(execution_ids)
        .map(|(driver, execution_id)| {
            let role = ReviewBatchMemberRole::from_leaf_driver_slug(driver)
                .ok_or_else(|| anyhow::anyhow!("review batch driver {driver:?} is not a leaf reviewer"))?;
            resolve_member_input(&registry, driver, role, classification, execution_id.clone())
        })
        .collect()
}

/// Build the sole member input for a post-merge batch: one `claude`-driven
/// `PostMergeReviewer` at `large` provider effort. Unlike
/// [`resolve_member_input`]'s shared `medium` leaf/supervisor policy, a
/// post-merge review has no corroborating leaves to catch what it misses —
/// it is dispatched at the driver's strongest reasoning tier available for
/// review work (`large` resolves to Claude's `xhigh` reasoning effort). The
/// model tier comes from the shared PostMerge row
/// ([`boss_engine_effort::review_role_defaults`]), not the persisted
/// classification, so live launches stay aligned with the router.
fn post_merge_member_input(
    registry: &boss_engine_driver::DriverRegistry,
    execution_id: String,
) -> Result<ReviewBatchMemberCreateInput> {
    let driver = "claude";
    let driver_descriptor = registry
        .get(driver)
        .ok_or_else(|| anyhow::anyhow!("review batch driver {driver:?} is not registered"))?
        .descriptor();
    let model_tier = boss_engine_effort::review_role_defaults(boss_engine_effort::ReviewSpawnRole::PostMerge)
        .model_tier
        .ok_or_else(|| anyhow::anyhow!("post-merge role defines a review model tier"))?;
    Ok(ReviewBatchMemberCreateInput::builder()
        .attempt(1)
        .provider_effort("large")
        .requested_driver(driver)
        .resolved_model((driver_descriptor.model_menu.review_model_for_tier)(model_tier))
        .role(ReviewBatchMemberRole::PostMergeReviewer)
        .status(ReviewBatchMemberStatus::Pending)
        .execution_id(execution_id)
        .build())
}

fn validate_batch_input(input: &ReviewBatchCreateInput, member_inputs: &[ReviewBatchMemberCreateInput]) -> Result<()> {
    if member_inputs.is_empty() {
        bail!("review batches require at least one member");
    }
    match input.phase {
        ReviewBatchPhase::PreMerge if input.merge_sha.is_some() => {
            bail!("pre_merge review batches must not include a merge SHA");
        }
        ReviewBatchPhase::PostMerge if input.merge_sha.is_none() => {
            bail!("post_merge review batches require a merge SHA");
        }
        ReviewBatchPhase::PostMerge if input.merge_sha.as_deref() != Some(input.target_sha.as_str()) => {
            bail!("post_merge review batches must key target_sha on the merge SHA (target_sha == merge_sha)");
        }
        _ => {}
    }
    for member in member_inputs {
        validate_member_input(input.phase, member)?;
    }
    Ok(())
}

fn create_review_batch_in_tx(
    tx: &rusqlite::Transaction<'_>,
    input: ReviewBatchCreateInput,
    member_inputs: &[ReviewBatchMemberCreateInput],
    generation: i64,
    explicit: bool,
) -> Result<(ReviewBatch, Vec<ReviewBatchMember>)> {
    validate_batch_input(&input, member_inputs)?;
    let classification_json = serde_json::to_string(&input.classification)?;
    let delta_rereview_arm = input.delta_rereview_arm;
    let batch_id = next_id("rvb");
    let now = now_string();
    tx.execute(
        "INSERT INTO pr_review_batches (
            id, cycle_root_id, base_sha, classification_json, created_at,
            phase, pr_number, pr_url, status, target_sha, updated_at,
            completed_at, final_verdict_proposal_id, merge_sha, generation, explicit,
            producing_work_item_id, single_reviewer, delta_rereview_arm
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'collecting', ?9, ?5, NULL, NULL, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            batch_id,
            input.cycle_root_id,
            input.base_sha,
            classification_json,
            now,
            input.phase.as_str(),
            input.pr_number,
            input.pr_url,
            input.target_sha,
            input.merge_sha,
            generation,
            explicit,
            input.legacy_task_id,
            input.single_reviewer_light,
            delta_rereview_arm.map(DeltaRereviewBatchArm::as_str),
        ],
    )?;

    let mut members = Vec::with_capacity(member_inputs.len());
    for input_member in member_inputs {
        members.push(insert_batch_member_in_tx(tx, &batch_id, input_member, &now)?);
    }

    let freshness_enabled: Option<String> = tx
        .query_row(
            "SELECT value FROM metadata WHERE key = 'review_batch_head_freshness'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if input.phase == ReviewBatchPhase::PreMerge && freshness_enabled.as_deref() != Some("false") {
        // Advance the cycle root's head-observation generation so any in-flight
        // poll probe that predates this admission is recognised as stale and
        // cannot overwrite `pr_head_sha` or supersede this newer batch.
        tx.execute(
            "UPDATE tasks
             SET pr_head_observation_generation = pr_head_observation_generation + 1
             WHERE id = ?1",
            params![input.cycle_root_id],
        )?;
    }

    Ok((
        ReviewBatch::builder()
            .id(batch_id)
            .generation(generation)
            .explicit(explicit)
            .single_reviewer(input.single_reviewer_light)
            .maybe_delta_rereview_arm(delta_rereview_arm)
            .cycle_root_id(input.cycle_root_id)
            .base_sha(input.base_sha)
            .classification(input.classification)
            .created_at(now.clone())
            .phase(input.phase)
            .pr_number(input.pr_number)
            .pr_url(input.pr_url)
            .status(ReviewBatchStatus::Collecting)
            .target_sha(input.target_sha)
            .updated_at(now)
            .maybe_merge_sha(input.merge_sha)
            .maybe_producing_work_item_id(input.legacy_task_id)
            .build(),
        members,
    ))
}

/// Insert one member row and return its typed form. Shared by
/// [`create_review_batch_in_tx`] (two leaf members at batch creation) and
/// [`try_advance_review_batch_quorum_in_tx`] (the single supervisor member,
/// added later once the leaves have settled).
fn insert_batch_member_in_tx(
    tx: &Transaction<'_>,
    batch_id: &str,
    input_member: &ReviewBatchMemberCreateInput,
    now: &str,
) -> Result<ReviewBatchMember> {
    let id = next_id("rvm");
    tx.execute(
        "INSERT INTO pr_review_batch_members (
            id, batch_id, attempt, created_at, provider_effort,
            requested_driver, resolved_model, role, status, updated_at,
            execution_id, report_proposal_id, terminal_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?4, ?10, NULL, NULL)",
        params![
            id,
            batch_id,
            input_member.attempt,
            now,
            input_member.provider_effort,
            input_member.requested_driver,
            input_member.resolved_model,
            input_member.role.as_str(),
            input_member.status.as_str(),
            input_member.execution_id,
        ],
    )?;
    if let Some(execution_id) = input_member.execution_id.as_deref() {
        match crate::driver_allocation::dispatch::refresh_execution_driver_decision_conn(tx, execution_id) {
            Ok(_) => {}
            Err(err) if err.is::<crate::DriverAllocationWait>() || err.is::<crate::DriverAllocationRefused>() => {}
            Err(err) => return Err(err),
        }
    }
    Ok(ReviewBatchMember::builder()
        .id(id)
        .batch_id(batch_id.to_owned())
        .attempt(input_member.attempt)
        .created_at(now.to_owned())
        .provider_effort(input_member.provider_effort.clone())
        .requested_driver(input_member.requested_driver.clone())
        .resolved_model(input_member.resolved_model.clone())
        .role(input_member.role)
        .status(input_member.status)
        .updated_at(now.to_owned())
        .maybe_execution_id(input_member.execution_id.clone())
        .build())
}

fn review_batch_for_target_in(
    conn: &rusqlite::Connection,
    cycle_root_id: &str,
    phase: ReviewBatchPhase,
    target_sha: &str,
) -> Result<Option<ReviewBatch>> {
    conn.query_row(
        &format!(
            "SELECT {REVIEW_BATCH_COLUMNS} FROM pr_review_batches \
             WHERE cycle_root_id = ?1 AND phase = ?2 AND target_sha = ?3 \
             ORDER BY generation DESC LIMIT 1"
        ),
        params![cycle_root_id, phase.as_str(), target_sha],
        map_review_batch,
    )
    .optional()
    .map_err(Into::into)
}

fn batch_executions_in_tx(tx: &rusqlite::Transaction<'_>, batch_id: &str) -> Result<Vec<WorkExecution>> {
    let mut statement = tx.prepare(
        "SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1 ORDER BY role ASC, attempt ASC, id ASC",
    )?;
    let execution_ids = statement
        .query_map(params![batch_id], |row| row.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    execution_ids
        .into_iter()
        .map(|execution_id| {
            let execution_id = execution_id
                .ok_or_else(|| anyhow::anyhow!("review batch {batch_id} has a member without an execution"))?;
            query_execution(tx, &execution_id)?
                .ok_or_else(|| anyhow::anyhow!("review batch {batch_id} references missing execution {execution_id}"))
        })
        .collect()
}

pub(crate) fn review_batch_by_id_in(conn: &rusqlite::Connection, batch_id: &str) -> Result<Option<ReviewBatch>> {
    conn.query_row(
        &format!("SELECT {REVIEW_BATCH_COLUMNS} FROM pr_review_batches WHERE id = ?1"),
        params![batch_id],
        map_review_batch,
    )
    .optional()
    .map_err(Into::into)
}

pub(crate) fn review_batch_members_in(conn: &rusqlite::Connection, batch_id: &str) -> Result<Vec<ReviewBatchMember>> {
    let mut statement = conn.prepare(
        "SELECT id, batch_id, attempt, created_at, provider_effort,
                requested_driver, resolved_model, role, status, updated_at,
                execution_id, report_proposal_id, terminal_at
         FROM pr_review_batch_members
         WHERE batch_id = ?1
         ORDER BY role ASC, attempt ASC, id ASC",
    )?;
    Ok(statement
        .query_map(params![batch_id], map_review_batch_member)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Historical leaf vocabulary; only roles persisted in a batch participate.
/// `ReviewBatchMemberRole::Supervisor` and `PostMergeReviewer` are never part
/// of the leaf quorum.
const LEAF_REVIEWER_ROLES: [ReviewBatchMemberRole; 4] = [
    ReviewBatchMemberRole::AgyReviewer,
    ReviewBatchMemberRole::ClaudeReviewer,
    ReviewBatchMemberRole::CodexReviewer,
    ReviewBatchMemberRole::GrokReviewer,
];

/// A role is settled once its latest attempt either reported, or failed
/// with no further retry possible (`retry_dead_review_batch_member` bounds
/// every retryable role — the three leaves and the supervisor — to at most
/// one retry, so `attempt >= 2` while `Failed` is terminal). Shared by the
/// leaf-quorum walk and the supervising-state walk so the bound lives in
/// one place.
pub(crate) fn member_attempt_is_settled(member: &ReviewBatchMember) -> bool {
    match member.status {
        ReviewBatchMemberStatus::Reported => true,
        ReviewBatchMemberStatus::Failed => member.attempt >= 2,
        ReviewBatchMemberStatus::Pending | ReviewBatchMemberStatus::Running => false,
    }
}

/// Roles the dead-member recovery sweep may retry once. `PostMergeReviewer`
/// is recovered by [`WorkDb::list_dead_post_merge_review_batch_member_candidates`]'s
/// dedicated sweep rather than the pre-merge one (its batch is never gated
/// on an open PR), but the retry mechanics themselves
/// ([`WorkDb::retry_dead_review_batch_member`]) are shared, so the role must
/// be accepted here too.
fn retryable_batch_member_role(role: ReviewBatchMemberRole) -> bool {
    leaf_reviewer_role(role)
        || role == ReviewBatchMemberRole::Supervisor
        || role == ReviewBatchMemberRole::PostMergeReviewer
}

/// The latest (highest-attempt) row for `role` among `members`, or `None` if
/// the role has no row at all (should not happen for a `collecting` batch,
/// but a caller must not panic on a data inconsistency).
pub(crate) fn latest_attempt_for_role(
    members: &[ReviewBatchMember],
    role: ReviewBatchMemberRole,
) -> Option<&ReviewBatchMember> {
    members.iter().filter(|m| m.role == role).max_by_key(|m| m.attempt)
}

/// The `repo_remote_url` any settled member's execution was launched with —
/// needed to spawn the supervisor's own execution, which
/// [`ReviewBatchCreateInput`] never persists on the batch row itself (only
/// [`WorkDb::create_pre_merge_review_batch`]'s caller supplies it, out of
/// band, for the three original leaf executions).
fn any_member_repo_remote_url(tx: &Transaction<'_>, members: &[ReviewBatchMember]) -> Result<String> {
    for member in members {
        let Some(execution_id) = member.execution_id.as_deref() else {
            continue;
        };
        if let Some(execution) = query_execution(tx, execution_id)? {
            return Ok(execution.repo_remote_url);
        }
    }
    bail!("review batch has no member execution to source repo_remote_url from")
}

/// What [`try_advance_review_batch_quorum_in_tx`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewBatchQuorumOutcome {
    /// The batch's members have not all settled yet (still `collecting`
    /// leaves in flight), or the batch is already past `supervising`. Not an
    /// error — most calls to this function are speculative "did this
    /// settle?" checks that resolve to nothing yet.
    NoOp,
    /// Two or three leaves reported; the supervisor member and its execution
    /// were just created and the batch moved to `supervising`.
    SupervisorDispatched,
    /// The supervisor reported; the batch moved to `applying` so the
    /// asynchronous verdict reconciler can materialize the outcome.
    Applying,
    /// Either fewer than two leaves reported (both exhausted their retry), or
    /// the supervisor exhausted its one retry without submitting a verdict.
    /// The batch moved to `failed` and a human-visible attention was filed —
    /// this is the "hold rather than produce a clean verdict" outcome.
    InsufficientQuorum,
}

/// Result of [`WorkDb::retry_dead_review_batch_member`]. Distinguishes a
/// freshly inserted retry from the two terminal cases so the recovery sweep
/// can log and count them separately.
#[derive(Debug)]
pub enum RetryDeadReviewBatchMember {
    /// A new pending member and ready execution were inserted for this role.
    /// Boxed because [`WorkExecution`] is far larger than the unit variants.
    Retried(Box<WorkExecution>),
    /// Not a retryable member, a retry already exists, or the role has not
    /// yet settled the rest of the batch (quorum was a no-op).
    NotRetried,
    /// This call itself moved the batch to `failed` and filed attention —
    /// typically a supervisor whose last attempt died, or a leaf whose
    /// exhausted retry just made leaf quorum decidable as insufficient.
    BatchFailed,
}

/// SQL predicate shared by attention and badge queries; the batch alias is `b`.
pub(crate) const NO_BATCH_MEMBER_STARTED: &str = "NOT EXISTS (SELECT 1 FROM pr_review_batch_members m
                 JOIN work_executions we ON we.id = m.execution_id
                 WHERE m.batch_id = b.id AND we.started_at IS NOT NULL)";

fn metadata_value_on(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| row.get(0))
        .optional()
        .map_err(Into::into)
}

/// True when an operator pause that holds PR reviews (`all_spawns`) is
/// persisted. The default `new_work` pause exempts reviews, so it does not
/// invert review-pool reservations; an absent scope resolves from the
/// persisted origin exactly as the coordinator's restore does. Breaker
/// pauses are transient and self-healing, so they neither defer admission
/// nor release existing reservations: this keeps the hold and the release
/// from depending on which handler happened to run.
fn reviews_held_by_persisted_pause_on(conn: &Connection) -> Result<bool> {
    use boss_engine_storage_values::dispatch_pause::{
        METADATA_KEY_DISPATCH_PAUSE_ORIGIN, METADATA_KEY_DISPATCH_PAUSE_SCOPE, METADATA_KEY_DISPATCH_PAUSED,
        operator_pause_holds_reviews,
    };
    let paused = metadata_value_on(conn, METADATA_KEY_DISPATCH_PAUSED)?;
    let origin = metadata_value_on(conn, METADATA_KEY_DISPATCH_PAUSE_ORIGIN)?;
    let scope = metadata_value_on(conn, METADATA_KEY_DISPATCH_PAUSE_SCOPE)?;
    Ok(operator_pause_holds_reviews(
        paused.as_deref(),
        origin.as_deref(),
        scope.as_deref(),
    ))
}

/// The persisted focus, treating an unreadable value as focus off. This
/// matches the coordinator's restore: holding every review because the
/// persisted value cannot be parsed would be the worse failure.
fn load_focus_or_off(conn: &Connection) -> boss_protocol::DispatchFocus {
    crate::dispatch_focus::load_dispatch_focus_on(conn).unwrap_or_else(|err| {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(?err, "persisted dispatch focus is unreadable; treating focus as off");
        });
        boss_protocol::DispatchFocus::default()
    })
}

/// Why a pre-merge batch for `cycle_root_id` must not occupy a reservation
/// right now: an all-spawns pause holds reviews, or focus mode is on and
/// the review is outside the set. `None` means admission may proceed to the
/// pool-capacity check.
///
/// `producing_work_item_id` is the item whose push is being reviewed when
/// that is not the root itself (a revision). Focus is resolved against both,
/// so a revision that is in scope on its own account (it was explicitly
/// launched) has its push reviewed even though the root that owns the PR is
/// not: see `dispatch_focus`.
pub(crate) fn pre_merge_dispatch_hold_on(
    conn: &Connection,
    cycle_root_id: &str,
    producing_work_item_id: Option<&str>,
) -> Result<Option<&'static str>> {
    if reviews_held_by_persisted_pause_on(conn)? {
        return Ok(Some("dispatch_paused"));
    }
    let focus = load_focus_or_off(conn);
    if !crate::dispatch_focus::pre_merge_review_in_dispatch_focus_on(
        conn,
        cycle_root_id,
        producing_work_item_id,
        &focus,
    )? {
        return Ok(Some("focus_mode"));
    }
    Ok(None)
}

/// Shared capacity marker used by the attention filer and board classifier.
pub(crate) const REVIEW_POOL_SLOT_ATTENTION_TITLE: &str = "Automated reviewer: waiting for a review-pool slot";

/// Marker used while pre-merge review waits on an unanswered deferred-scope
/// owner question. Distinct from [`REVIEW_POOL_SLOT_ATTENTION_TITLE`] so the
/// board does not classify this as a review-pool capacity hold.
pub(crate) const REVIEW_HELD_FOR_DEFERRED_SCOPE_QUESTION_TITLE: &str =
    "Review held until you answer the deferred-scope question";

/// Title and body of the review-admission-deferred attention item. The one
/// copy of this text: every filer goes through
/// [`file_admission_deferred_attention_in_tx`] or
/// [`WorkDb::file_admission_deferred_attention`].
fn admission_deferred_attention_text(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
) -> Result<(&'static str, String)> {
    let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
    let (title, remediation) = if crate::deferred_scope_owner_gate::has_open_question_for_item_or_root(
        conn,
        work_item_id,
    )? {
        (
            REVIEW_HELD_FOR_DEFERRED_SCOPE_QUESTION_TITLE,
            "the owner still has an unanswered deferred-scope question on this item. Automatic review waits until that question is answered".to_owned(),
        )
    } else {
        match pre_merge_dispatch_hold_on(conn, &root, Some(work_item_id))? {
            Some("focus_mode") => {
                let command = crate::dispatch::parent_review_command(conn, &root, Some(pr_url))?;
                (
                    "Automated reviewer: held by focus mode",
                    format!(
                        "dispatch focus mode excludes this PR. A free review-pool slot alone will not start it. To explicitly start this review through focus mode, run `{command}`. Other dispatch constraints still apply"
                    ),
                )
            }
            Some(_) => (
                "Automated reviewer: dispatch paused",
                "an all-spawns dispatch pause is holding this PR. Resume dispatch to allow automatic review".to_owned(),
            ),
            None => (
                REVIEW_POOL_SLOT_ATTENTION_TITLE,
                "the review-pool reservation capacity is full. Automatic review waits for a free reservation"
                    .to_owned(),
            ),
        }
    };
    Ok((
        title,
        format!(
            "Pre-merge review for {pr_url} was deferred because {remediation}. Dismiss this item once that pass starts."
        ),
    ))
}

pub(crate) fn file_admission_deferred_attention_in_tx(
    tx: &Transaction<'_>,
    work_item_id: &str,
    pr_url: &str,
) -> Result<()> {
    // Deleted roots and producing tasks no longer need an admission marker.
    if crate::query_task(tx, work_item_id)?.is_none_or(|task| task.deleted_at.is_some()) {
        return Ok(());
    }
    let (title, body) = admission_deferred_attention_text(tx, work_item_id, pr_url)?;
    crate::workitems::upsert_refreshing_work_item_attention_in_tx(
        tx,
        work_item_id,
        PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
        title,
        &body,
    )
}

/// Record, on a revision held for review, the PR head that review is for.
///
/// A held revision is released by the batch that settles the head it pushed,
/// matched on `work_executions.revision_stop_contributed_head` (see
/// [`release_held_revision_after_terminal_batch_in_tx`] and
/// `review_verdict_apply::advance_held_revision_after_verdict_in_tx`). Both
/// completion paths stamp that column with the head the run finished at: a
/// worker's Stop boundary, and a declared delivery. That is the head at the
/// end of the run, which is not always the head a review is admitted at: the
/// pull request can move again before admission reads it, and a deferred
/// admission creates no batch to take the head from. Without this the column
/// would name a head no batch reviews, and no batch, however it was later
/// started, could find the revision again.
///
/// Admission knows both halves: the revision it is asked to review for and
/// the head it was handed, which contains everything that revision pushed.
/// So it records that head here, on the same row the release reads (the
/// revision's latest completed `revision_implementation` run). A retry after
/// the PR has moved re-points it: the batch that will settle this revision's
/// push is the one admitted at the head the PR has now, not at the head it
/// had when the revision finished. Several revisions of one cycle can
/// therefore be held for the same head, and the release takes all of them.
///
/// Nothing is written while the revision has a run that has not finished:
/// that run stamps its own head at its Stop, and the older run before it is
/// not the push under review. The column's other readers gate a live run on
/// it and never read a finished one.
pub(crate) fn record_awaited_review_head_in_tx(
    tx: &Transaction<'_>,
    revision_id: &str,
    target_sha: &str,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE work_executions
         SET revision_stop_contributed_head = ?2
         WHERE id = (
                 SELECT latest.id FROM work_executions latest
                 WHERE latest.work_item_id = ?1
                   AND latest.kind = 'revision_implementation'
                   AND latest.status = 'completed'
                 ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1
               )
           AND NOT EXISTS (
                 SELECT 1 FROM work_executions unfinished
                 WHERE unfinished.work_item_id = ?1
                   AND unfinished.kind = 'revision_implementation'
                   AND unfinished.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
               )",
        params![revision_id, target_sha],
    )?;
    if changed > 0 && !target_sha.is_empty() {
        // The head is recorded now, so a review can find the revision.
        crate::held_revision_release::resolve_unplaceable_attention_in_tx(tx, revision_id)?;
    }
    Ok(())
}

/// Resolve the review-admission-deferred marker on `cycle_root_id` and on the
/// revisions of its chain that the batch at `target_sha` covers.
///
/// The marker says a review of this PR is waiting to be admitted. A batch at
/// `target_sha` settles that for the root and for every revision awaiting that
/// head. A revision whose latest completed run records a different awaited
/// head (see [`record_awaited_review_head_in_tx`]) pushed something this batch
/// did not review, so its review is still deferred and its marker stays. A
/// revision with no recorded head is resolved too: an explicit
/// `bossctl review start` is admitted against the root while the marker sits
/// on a revision admission never got to stamp.
pub(crate) fn resolve_admission_deferred_attention_for_cycle_in_tx(
    tx: &Transaction<'_>,
    cycle_root_id: &str,
    target_sha: &str,
) -> Result<()> {
    let ids = crate::chain_helpers::collect_chain_revision_ids_including_deleted(tx, cycle_root_id)?;
    for id in ids {
        let awaited: Option<String> = tx
            .query_row(
                "SELECT revision_stop_contributed_head FROM work_executions
                 WHERE work_item_id = ?1 AND kind = 'revision_implementation' AND status = 'completed'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if awaited
            .as_deref()
            .is_none_or(|head| head.is_empty() || head == target_sha)
        {
            crate::resolve_attention_kind_in_tx(tx, &id, PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)?;
        }
    }
    crate::resolve_attention_kind_in_tx(tx, cycle_root_id, PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)?;
    Ok(())
}

pub(crate) fn resolve_cycle_bound_attention_for_cycle_in_tx(tx: &Transaction<'_>, cycle_root_id: &str) -> Result<()> {
    let ids = crate::chain_helpers::collect_chain_revision_ids_including_deleted(tx, cycle_root_id)?;
    for id in ids {
        crate::resolve_attention_kind_in_tx(
            tx,
            &id,
            boss_engine_storage_values::attention_kinds::PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
        )?;
    }
    crate::resolve_attention_kind_in_tx(
        tx,
        cycle_root_id,
        boss_engine_storage_values::attention_kinds::PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND,
    )?;
    Ok(())
}

/// Drop never-started pre-merge batches whose members cannot dispatch under
/// the current focus set or an all-spawns pause, freeing their reservations.
///
/// Deleting (after abandoning member executions) rather than failing the
/// batch preserves the automatic remint generation cap: a later admission
/// of the same head is generation 1 again, matching "this batch was never
/// admitted". A batch with any member `started_at` keeps its reservation, as
/// does one with a member past `ready` (for example `claimed`, mid cube
/// setup): abandoning it would fail the in-flight spawn and free a
/// reservation while a physical slot is still held.
fn release_unstartable_pre_merge_review_reservations_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
) -> Result<Vec<String>> {
    let reviews_held = reviews_held_by_persisted_pause_on(tx)?;
    let focus = load_focus_or_off(tx);
    if !reviews_held && !focus.is_active() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, String, Option<String>)> = {
        let mut statement = tx.prepare(&format!(
            "SELECT b.id, b.cycle_root_id, b.pr_url, b.producing_work_item_id
             FROM pr_review_batches b
             WHERE b.phase = 'pre_merge'
               AND b.status NOT IN ('completed', 'failed')
               AND b.explicit = 0
               AND {NO_BATCH_MEMBER_STARTED}
               AND NOT EXISTS (SELECT 1 FROM pr_review_batch_members m
                               JOIN work_executions we ON we.id = m.execution_id
                               WHERE m.batch_id = b.id
                                 AND we.status NOT IN ('queued', 'ready', 'waiting_dependency',
                                                       'completed', 'abandoned', 'failed',
                                                       'cancelled', 'orphaned'))
             ORDER BY b.created_at ASC, b.id ASC"
        ))?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let now = now_string();
    let mut released = Vec::new();
    for (batch_id, cycle_root_id, pr_url, producing_work_item_id) in rows {
        if !reviews_held
            && crate::dispatch_focus::pre_merge_review_in_dispatch_focus_on(
                tx,
                &cycle_root_id,
                producing_work_item_id.as_deref(),
                &focus,
            )?
        {
            continue;
        }
        let member_execution_ids: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT we.id, we.work_item_id
                 FROM work_executions we
                 JOIN pr_review_batch_members m ON m.execution_id = we.id
                 WHERE m.batch_id = ?1
                   AND we.status IN ('queued', 'ready', 'waiting_dependency')",
            )?;
            stmt.query_map(params![batch_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        crate::task_status_audit::abandon(
            tx,
            crate::task_status_audit::abandon_cause::REVIEW_RESERVATION_RELEASED,
            "UPDATE work_executions
             SET status = 'abandoned', finished_at = ?2
             WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
               AND status IN ('queued', 'ready', 'waiting_dependency')",
            params![batch_id, now],
        )?;
        for (execution_id, work_item_id) in &member_execution_ids {
            stage_execution_terminal(pending, tx, execution_id, work_item_id)?;
        }
        tx.execute("DELETE FROM pr_review_batches WHERE id = ?1", params![batch_id])?;
        file_admission_deferred_attention_in_tx(tx, &cycle_root_id, &pr_url)?;
        if let Some(producing_id) = producing_work_item_id
            && producing_id != cycle_root_id
        {
            file_admission_deferred_attention_in_tx(tx, &producing_id, &pr_url)?;
        }
        tracing::info!(
            batch_id = %batch_id,
            cycle_root_id = %cycle_root_id,
            reviews_held,
            "released never-started pre-merge review reservation held by focus or all-spawns pause"
        );
        released.push(batch_id);
    }
    Ok(released)
}

/// A failed leaf whose latest attempt never reached a review session: the
/// member's execution has no `started_at`, so it died in pre-start dispatch
/// (workspace lease, bookmark recovery, change create, spawn) and
/// `last_error` holds the engine's reason.
struct NeverStartedLeaf {
    role: ReviewBatchMemberRole,
    attempt: i64,
    last_error: Option<String>,
}

/// Failed leaves whose latest attempt never started, over the batch leaf roles.
fn failed_leaves(tx: &Transaction<'_>, members: &[ReviewBatchMember]) -> Result<Vec<NeverStartedLeaf>> {
    let mut never_started = Vec::new();
    for role in LEAF_REVIEWER_ROLES {
        let Some(member) = latest_attempt_for_role(members, role) else {
            continue;
        };
        if member.status != ReviewBatchMemberStatus::Failed {
            continue;
        }
        let Some(execution_id) = member.execution_id.as_deref() else {
            continue;
        };
        if let Some(execution) = query_execution(tx, execution_id)?
            && execution.started_at.is_none()
        {
            never_started.push(NeverStartedLeaf {
                role,
                attempt: member.attempt,
                last_error: execution.last_error,
            });
        }
    }
    Ok(never_started)
}

/// Title and body of the `pr_review_quorum_failed` attention for a batch
/// whose leaves settled with fewer than two reports. Explains these conditions
/// when they hold:
///
/// - no member of the batch ever started a review session (a dispatch
///   problem, not a verdict), with each role's last pre-start error; and
/// - this batch is the last generation the engine mints on its own for
///   this head ([`MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS`]), so nothing
///   will review the head again without a human.
///
/// Both conditions also determine the card's failed-to-start review badge
/// (`review_badge::failed_to_start_badges`), so the item carries the state
/// rather than only the attention list.
fn insufficient_quorum_attention(
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    members: &[ReviewBatchMember],
) -> Result<(String, String)> {
    let never_started = failed_leaves(tx, members)?;
    let none_started: bool = tx.query_row(
        &format!("SELECT {NO_BATCH_MEMBER_STARTED} FROM pr_review_batches b WHERE b.id = ?1"),
        [&batch.id],
        |row| row.get(0),
    )?;
    let mut title = "Automated reviewer: insufficient quorum".to_owned();
    let mut body = format!(
        "Fewer than two independent reviewers reported for {} (batch `{}`) — the remaining \
         role(s) exhausted their retry without submitting a report. The review cannot \
         produce a consolidated verdict without at least two independent reports.",
        batch.pr_url, batch.id,
    );
    if none_started {
        title.push_str(" (reviewers never started)");
        body.push_str(
            "\n\nNone of the failed reviewers reached a review session: every attempt failed \
             before start (workspace lease, recovery positioning, change create or spawn), so \
             this is a dispatch problem, not a finding about the PR. Last pre-start error per role:\n",
        );
        for leaf in &never_started {
            body.push_str(&format!(
                "- `{}` attempt {}: {}\n",
                leaf.role.as_str(),
                leaf.attempt,
                leaf.last_error.as_deref().unwrap_or("(no error recorded)"),
            ));
        }
    }
    if batch.phase == ReviewBatchPhase::PreMerge {
        if batch.generation >= MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS {
            body.push_str(&format!(
                "\n\nThis was generation {} of the {MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS} review \
                 batches the engine mints on its own for one head: it will not schedule another \
                 review of head `{}`. The card's review badge shows the head as {} until a review \
                 is started explicitly (`bossctl review start`) or a new head is pushed.",
                batch.generation,
                batch.target_sha,
                if none_started {
                    "\"AI review failed to start\""
                } else {
                    "\"No AI review scheduled\""
                },
            ));
        } else {
            body.push_str(
                "\n\nIf the PR is still open and this head is still current, the deferred-admission \
                 sweep re-admits one replacement batch for it on its own.",
            );
        }
    }
    Ok((title, body))
}

/// Stamp a batch `failed` and file the shared `pr_review_quorum_failed`
/// attention. Used by every terminal-failure destination of the quorum
/// machine (insufficient leaf reports, exhausted supervisor, moved head)
/// so they stay on one kind and one write path.
pub(crate) fn fail_review_batch_with_attention(
    pending: &mut PendingEvents,
    tx: &Transaction<'_>,
    batch: &ReviewBatch,
    now: &str,
    title: &str,
    body_markdown: String,
) -> Result<()> {
    tx.execute(
        "UPDATE pr_review_batches SET status = 'failed', completed_at = ?2, updated_at = ?2, quota_parked_reason = NULL, quota_parked_until = NULL WHERE id = ?1",
        params![batch.id, now],
    )?;
    crate::workitems::insert_attention_item_row(
        tx,
        &CreateAttentionItemInput::builder()
            .work_item_id(batch.cycle_root_id.clone())
            .kind("pr_review_quorum_failed")
            .title(title)
            .body_markdown(body_markdown)
            .build(),
    )?;
    // A batch failure is a terminal review decision too. Release every
    // revision held `active` for exactly this immutable target. A revision
    // that admission later re-pointed at a newer head (see
    // `record_awaited_review_head_in_tx`) is not matched and stays held.
    //
    // The revisions queued behind a released one are cascaded in the same
    // transaction. Their board events are staged on `pending`; a caller that
    // owns the commit publishes them with `commit_and_publish`. Nested
    // callers (proposal apply) pass the same `pending` through to that
    // commit so the board learns the dependent is no longer gated.
    for released_id in
        release_held_revision_after_terminal_batch_in_tx(tx, &batch.cycle_root_id, &batch.target_sha, now)?
    {
        crate::cascade_dependents_after_prereq_status_change(pending, tx, &released_id, "in_review", now)?;
    }
    if batch.phase == ReviewBatchPhase::PreMerge {
        let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
            tx,
            pending,
            &batch.cycle_root_id,
            "review_ended_without_verdict",
            Some(&batch.target_sha),
        )?;
    }
    Ok(())
}

/// Release every revision of `cycle_root_id` held for `target_sha`, once the
/// pre-merge batch for that head has reached a terminal decision, and return
/// the ones that moved to `in_review`. The caller decides whether to cascade
/// to their dependents in the same transaction; the dependency-unblock sweep
/// catches those it does not.
fn release_held_revision_after_terminal_batch_in_tx(
    tx: &Transaction<'_>,
    cycle_root_id: &str,
    target_sha: &str,
    now: &str,
) -> Result<Vec<String>> {
    // Every revision held for this head: admission can point more than one
    // at it (see `record_awaited_review_head_in_tx`).
    let mut released = Vec::new();
    for revision_id in crate::held_revision_release::held_revision_ids_for_head_in_tx(tx, cycle_root_id, target_sha)? {
        if WorkDb::advance_held_pending_review_task_to_in_review_in_tx(tx, &revision_id, now)? {
            // The review this revision was held for has reached its decision.
            crate::resolve_attention_kind_in_tx(tx, &revision_id, PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND)?;
            released.push(revision_id);
        }
    }
    // Log every revision left held `active`, raise an attention item on any
    // with no recorded head, and reconcile any open item on revisions that are
    // no longer unplaceable.
    crate::held_revision_release::report_revisions_left_held_in_tx(
        tx,
        cycle_root_id,
        target_sha,
        crate::held_revision_release::HeldRevisionDecision::BatchTerminal,
    )?;
    Ok(released)
}

/// What settling a revision's review hold against a pull-request head found.
/// See [`WorkDb::settle_revision_review_hold`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewHoldSettlement {
    /// The pre-merge batch for the head has not reached its decision. That
    /// decision releases the revision.
    AwaitingBatch { batch_id: String },
    /// The review of the head had already reached its decision, so the
    /// revision moved to `in_review` in this call.
    Released {
        batch_id: String,
        batch_status: ReviewBatchStatus,
    },
    /// No pre-merge batch exists for the head. Admission has to create one,
    /// or record why it cannot.
    NoBatch,
    /// The item is not a revision held for review at the head: it is not a
    /// revision, it is not `active` with a bound pull request, a writer run
    /// of it has not finished, or it has no finished run to record the head
    /// on.
    NotHeld,
}

/// File one durable, work-item-scoped alarm for every batch that has an
/// accepted report but a still-live member execution. Both recovery sweeps
/// call [`crate::WorkDb::sweep_reported_live_review_batch_members`],
/// which calls this, before their ordinary candidate/reap queries: neither
/// is allowed to mistake the impossible `reported` + live combination for
/// harmless ineligibility.
///
/// A reporting member is exempted while it reported less than
/// [`REVIEW_BATCH_REPORTED_MEMBER_GRACE_SECS`]
/// ago: that is the normal, self-resolving span between the verdict's member
/// row committing and `finalize_accepted_review_batch_member` reaping its
/// pane, not the invariant violation this alarm exists to catch. Past the
/// grace window a stuck supervisor is exactly as alarming as a stuck leaf.
///
/// `ClearedBy::ProducerReconciles`: this function IS the producer, called on
/// every sweep pass, so it also resolves any open item whose cycle root no
/// longer appears in the freshly recomputed reported-live set — the
/// consolidator (or leaf) that was genuinely stuck got torn down, or the
/// grace window is not yet a bug this pass needs to keep asserting.
fn file_reported_live_review_batch_member_attentions(conn: &mut Connection) -> Result<()> {
    let grace_cutoff = (boss_engine_utils::epoch_time::now_epoch_secs() as u64)
        .saturating_sub(REVIEW_BATCH_REPORTED_MEMBER_GRACE_SECS)
        .to_string();
    let reported_live_members: Vec<(String, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT batch.cycle_root_id, batch.id, member.execution_id
             FROM pr_review_batch_members member
             JOIN pr_review_batches batch ON batch.id = member.batch_id
             JOIN work_executions execution ON execution.id = member.execution_id
             WHERE member.status = 'reported'
               AND execution.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
               AND NOT (
                 member.terminal_at IS NOT NULL
                 AND CAST(member.terminal_at AS INTEGER) >= CAST(?1 AS INTEGER)
               )
             ORDER BY batch.id, member.execution_id",
        )?;
        statement
            .query_map(params![grace_cutoff], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    };

    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

    // Auto-clear first: a cycle root with an open alarm that no longer
    // appears in the set just recomputed above has had its condition
    // resolve (teardown succeeded, or a supervisor is within its normal
    // grace window) since the last pass raised it.
    let still_flagged: std::collections::HashSet<&str> = reported_live_members
        .iter()
        .map(|(cycle_root_id, _, _)| cycle_root_id.as_str())
        .collect();
    let previously_open: Vec<String> = {
        let mut statement =
            tx.prepare("SELECT DISTINCT work_item_id FROM work_attention_items WHERE kind = ?1 AND status = 'open'")?;
        statement
            .query_map(params![PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    for work_item_id in previously_open {
        if !still_flagged.contains(work_item_id.as_str()) {
            crate::dispatch_helpers::resolve_attention_kind_in_tx(
                &tx,
                &work_item_id,
                PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND,
            )?;
        }
    }

    for (cycle_root_id, batch_id, execution_id) in reported_live_members {
        crate::attention_filing::require_registered_attention_kind(PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND)?;
        if crate::attention_filing::reraise_open_work_item_attention(
            &tx,
            &cycle_root_id,
            PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND,
        )?
        .is_none()
        {
            crate::workitems::insert_attention_item_row(
                &tx,
                &CreateAttentionItemInput::builder()
                    .work_item_id(cycle_root_id)
                    .kind(PR_REVIEW_REPORTED_MEMBER_LIVE_ATTENTION_KIND)
                    .title("Automated reviewer: accepted report still owns a live pane")
                    .body_markdown(format!(
                        "Review batch `{batch_id}` member execution `{execution_id}` accepted its report but \
                         remains live. Report acceptance must terminalize the reviewer and release its pane; \
                         inspect the execution and its teardown failure before resuming the batch."
                    ))
                    .build(),
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// The persisted-membership quorum state machine for one review batch.
///
/// Idempotent and safe to call redundantly from multiple hook points (a leaf
/// report accepted, a leaf finalized failed, a leaf's retry exhausted, the
/// supervisor's verdict accepted, the supervisor finalized failed): it reads
/// the batch's current status and every member's current state fresh each
/// time, and only acts when that snapshot has just become decidable.
///
/// - `collecting`: once every leaf role has settled (reported, or failed with
///   its one retry exhausted), advance based on how many reported.
///   `>= 2` dispatches the supervisor (`supervising`); `< 2` fails the batch
///   — the "fewer than two reports must hold rather than produce a clean
///   verdict" requirement. Still-in-flight roles are a no-op.
/// - `supervising`: once the supervisor's latest attempt has settled
///   (reported, or failed with its one retry exhausted — the same bound
///   as a leaf), advance to `applying` (verdict reconciler will complete
///   the batch) or `failed` accordingly. A failed attempt-1 supervisor is
///   a no-op so the recovery sweep can insert the retry rather than
///   failing the batch the moment Stop (or a death stamp) lands.
/// - Any other status (`applying`, `completed`, `failed`): no-op. This is
///   what makes redundant calls safe.
///
/// Must be called inside an already-open transaction — see
/// [`WorkDb::try_advance_review_batch_quorum`] for the standalone wrapper.
/// Board events from a cascade on failure are staged on `pending`; the
/// caller publishes them with its commit.
pub(crate) fn try_advance_review_batch_quorum_in_tx(
    tx: &Transaction<'_>,
    batch_id: &str,
    registry: &boss_engine_driver::DriverRegistry,
    pending: &mut PendingEvents,
) -> Result<ReviewBatchQuorumOutcome> {
    let Some(batch) = review_batch_by_id_in(tx, batch_id)? else {
        return Ok(ReviewBatchQuorumOutcome::NoOp);
    };
    let members = review_batch_members_in(tx, batch_id)?;
    let now = now_string();

    match batch.status {
        ReviewBatchStatus::Collecting if batch.phase == ReviewBatchPhase::PostMerge => {
            // A post-merge batch has exactly one member (`PostMergeReviewer`)
            // and no leaf/supervisor split: that sole member's own report IS
            // the batch's verdict, so `collecting` advances straight to
            // `applying` on it settling, mirroring what the `supervising`
            // arm below does for the leaf/supervisor topology — just without
            // the intermediate supervisor-dispatch step.
            match latest_attempt_for_role(&members, ReviewBatchMemberRole::PostMergeReviewer) {
                Some(member) if member.status == ReviewBatchMemberStatus::Reported => {
                    let proposal_id = member.report_proposal_id.clone().ok_or_else(|| {
                        anyhow::anyhow!("reported post-merge reviewer member is missing its report_proposal_id")
                    })?;
                    tx.execute(
                        "UPDATE pr_review_batches
                             SET status = 'applying', updated_at = ?2, final_verdict_proposal_id = ?3
                             WHERE id = ?1",
                        params![batch_id, now, proposal_id],
                    )?;
                    Ok(ReviewBatchQuorumOutcome::Applying)
                }
                Some(member) if member_attempt_is_settled(member) => {
                    fail_review_batch_with_attention(
                        pending,
                        tx,
                        &batch,
                        &now,
                        "Automated reviewer: post-merge review did not produce a verdict",
                        format!(
                            "The post-merge reviewer for {} (batch `{batch_id}`) exhausted its one retry \
                             without submitting a review verdict. The landed-code review cannot produce a \
                             consolidated verdict.",
                            batch.pr_url,
                        ),
                    )?;
                    Ok(ReviewBatchQuorumOutcome::InsufficientQuorum)
                }
                _ => Ok(ReviewBatchQuorumOutcome::NoOp),
            }
        }
        ReviewBatchStatus::Collecting if batch.single_reviewer => {
            crate::review_batch_solo::try_advance_solo_pre_merge_quorum_in_tx(tx, &batch, &members, &now, pending)
        }
        ReviewBatchStatus::Collecting => {
            let mut reported = 0usize;
            // Membership is immutable: legacy batches retain their third leaf
            // and its retry/quorum behavior; new batches wait for both leaves.
            for role in LEAF_REVIEWER_ROLES
                .into_iter()
                .filter(|role| members.iter().any(|member| member.role == *role))
            {
                match latest_attempt_for_role(&members, role) {
                    Some(member) if member_attempt_is_settled(member) => {
                        if member.status == ReviewBatchMemberStatus::Reported {
                            reported += 1;
                        }
                    }
                    _ => return Ok(ReviewBatchQuorumOutcome::NoOp),
                }
            }

            if reported >= 2 {
                let repo_remote_url = any_member_repo_remote_url(tx, &members)?;
                let execution = insert_execution(
                    tx,
                    CreateExecutionInput::builder()
                        .work_item_id(batch.cycle_root_id.clone())
                        .kind(ExecutionKind::PrReview)
                        .status(ExecutionStatus::Ready)
                        .repo_remote_url(repo_remote_url)
                        .build(),
                )?;
                let member_input = resolve_member_input(
                    registry,
                    "claude",
                    ReviewBatchMemberRole::Supervisor,
                    &batch.classification,
                    execution.id.clone(),
                )?;
                validate_member_input(batch.phase, &member_input)?;
                insert_batch_member_in_tx(tx, batch_id, &member_input, &now)?;
                tx.execute(
                    "UPDATE pr_review_batches SET status = 'supervising', updated_at = ?2 WHERE id = ?1",
                    params![batch_id, now],
                )?;
                crate::review_batch_quota::reconcile_single_review_batch_for_quota_in_tx(tx, batch_id, pending)?;
                Ok(ReviewBatchQuorumOutcome::SupervisorDispatched)
            } else {
                let (title, body) = insufficient_quorum_attention(tx, &batch, &members)?;
                fail_review_batch_with_attention(pending, tx, &batch, &now, &title, body)?;
                Ok(ReviewBatchQuorumOutcome::InsufficientQuorum)
            }
        }
        ReviewBatchStatus::Supervising => match latest_attempt_for_role(&members, ReviewBatchMemberRole::Supervisor) {
            Some(member) if member.status == ReviewBatchMemberStatus::Reported => {
                let proposal_id = member
                    .report_proposal_id
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("reported supervisor member is missing its report_proposal_id"))?;
                tx.execute(
                    "UPDATE pr_review_batches
                         SET status = 'applying', updated_at = ?2, final_verdict_proposal_id = ?3
                         WHERE id = ?1",
                    params![batch_id, now, proposal_id],
                )?;
                Ok(ReviewBatchQuorumOutcome::Applying)
            }
            Some(member) if member_attempt_is_settled(member) => {
                fail_review_batch_with_attention(
                    pending,
                    tx,
                    &batch,
                    &now,
                    "Automated reviewer: supervisor did not produce a verdict",
                    format!(
                        "The consolidating supervisor for {} (batch `{batch_id}`) exhausted its \
                         one retry without submitting a review-verdict proposal. The review \
                         cannot produce a consolidated verdict.",
                        batch.pr_url,
                    ),
                )?;
                Ok(ReviewBatchQuorumOutcome::InsufficientQuorum)
            }
            _ => Ok(ReviewBatchQuorumOutcome::NoOp),
        },
        ReviewBatchStatus::Applying | ReviewBatchStatus::Completed | ReviewBatchStatus::Failed => {
            Ok(ReviewBatchQuorumOutcome::NoOp)
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Atomically create a review batch and all of its initial member attempts.
    ///
    /// SQLite enforces one batch per `(cycle_root_id, phase, target_sha,
    /// generation)` and one attempt per `(batch_id, role, attempt)`.
    /// In-process validation adds the phase/role contract that a row-local
    /// SQL constraint cannot express.
    pub fn create_review_batch(
        &self,
        input: ReviewBatchCreateInput,
        member_inputs: &[ReviewBatchMemberCreateInput],
    ) -> Result<(ReviewBatch, Vec<ReviewBatchMember>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let created = create_review_batch_in_tx(&tx, input, member_inputs, 1, false)?;
        tx.commit()?;
        Ok(created)
    }

    /// Whether the review pool's weighted reservation accounting has room
    /// for one more non-terminal batch of `phase` right now. See
    /// [`can_admit_review_batch_in_tx`] for the pre-merge-priority rule.
    ///
    /// Read-only: runs the same check on its own deferred transaction, which
    /// is dropped (rolled back) on return; callers already inside a write
    /// use [`can_admit_review_batch_in_tx`]. Production callers today go
    /// through [`Self::create_pre_merge_review_batch`]; this method exists
    /// so tests (and the post-merge wiring, which does not yet create
    /// batches outside tests) can assert the admission arithmetic without
    /// inserting a row. The `PostMerge` arm of
    /// [`can_admit_review_batch_in_tx`] is likewise only reached from tests
    /// until post-merge batch creation is wired.
    pub fn can_admit_review_batch(&self, phase: ReviewBatchPhase) -> Result<bool> {
        self.can_admit_review_batch_for_pool(phase, boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE)
    }

    /// Like [`Self::can_admit_review_batch`], but using `review_pool_size` as
    /// the reservation capacity (clamped to
    /// [`boss_engine_storage_values::pool_policy::MAX_REVIEW_POOL_SIZE`]). Production passes
    /// `WorkConfig.review_pool_size` so a smaller `BOSS_REVIEW_POOL_SIZE`
    /// cannot oversubscribe the physical pool.
    pub fn can_admit_review_batch_for_pool(&self, phase: ReviewBatchPhase, review_pool_size: usize) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        can_admit_review_batch_in_tx(&tx, phase, reservation_capacity(review_pool_size))
    }

    /// Release reservation-holding pre-merge batches whose members cannot
    /// start under the current dispatch focus set or an all-spawns pause.
    ///
    /// A batch with any member that has `started_at` keeps its reservation.
    /// Each released batch is deleted after its never-started member
    /// executions are abandoned, and its cycle root is filed as
    /// [`PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND`] so the deferred-admission
    /// sweep retries once the hold lifts. Returns the released batch ids.
    pub fn release_unstartable_pre_merge_review_reservations(&self) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let released = release_unstartable_pre_merge_review_reservations_in_tx(&tx, &mut pending)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(released)
    }

    /// Skip remote metadata only when a held root has no review history that
    /// could settle it. Any batch, verdict or legacy reviewer requires the
    /// normal immutable-head checks, even while spawning is held.
    pub fn pre_merge_review_hold_without_history(
        &self,
        cycle_root_id: &str,
        work_item_id: &str,
    ) -> Result<Option<&'static str>> {
        let conn = self.connect()?;
        let hold = pre_merge_dispatch_hold_on(&conn, cycle_root_id, Some(work_item_id))?;
        if hold.is_none() {
            return Ok(None);
        }
        let has_history: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pr_review_batches WHERE cycle_root_id = ?1)
                 OR EXISTS(SELECT 1 FROM pr_review_verdicts WHERE work_item_id IN (?1, ?2))
                 OR EXISTS(SELECT 1 FROM work_executions
                           WHERE work_item_id IN (?1, ?2) AND kind = 'pr_review'
                             AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned'))",
            params![cycle_root_id, work_item_id],
            |row| row.get(0),
        )?;
        Ok(if has_history { None } else { hold })
    }

    /// File (or re-raise and refresh) the review-admission-deferred attention
    /// item for `work_item_id`. The single filer behind the pool-full,
    /// focus-hold and all-spawns-hold paths.
    pub fn file_admission_deferred_attention(&self, work_item_id: &str, pr_url: &str) -> Result<()> {
        let (title, body) = {
            let conn = self.connect()?;
            admission_deferred_attention_text(&conn, work_item_id, pr_url)?
        };
        self.upsert_refreshing_work_item_attention(
            work_item_id,
            PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
            title,
            &body,
        )
    }

    /// Settle the review hold of `revision_id` against the pull-request head
    /// `target_sha`: record that head as the one the revision is held for
    /// and, when the pre-merge batch for it has already reached a terminal
    /// decision, release the revision now.
    ///
    /// A held revision is otherwise released only at the moment a batch
    /// reaches its decision, by the head recorded on the revision then (see
    /// [`record_awaited_review_head_in_tx`]). That is an edge, and a
    /// revision can come to be held for a head after the edge has passed:
    /// its run finishes after another row's batch for the same head was
    /// admitted and decided, or the batch decides between a completion's
    /// admission call and its completion write. Nothing pending would then
    /// release it. Every path that takes or keeps the hold for a head it
    /// knows calls this, so the hold is decided by the batch's state and
    /// not by the order the two writes happened in.
    ///
    /// Both decisions release: a verdict, and a failure (see
    /// [`fail_review_batch_with_attention`]). Dependents of a released
    /// revision are cascaded in the same transaction.
    pub fn settle_revision_review_hold(&self, revision_id: &str, target_sha: &str) -> Result<ReviewHoldSettlement> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cycle_root_id = crate::chain_helpers::chain_root(&tx, revision_id)?;
        if cycle_root_id == revision_id {
            return Ok(ReviewHoldSettlement::NotHeld);
        }
        record_awaited_review_head_in_tx(&tx, revision_id, target_sha)?;
        let Some(batch) = review_batch_for_target_in(&tx, &cycle_root_id, ReviewBatchPhase::PreMerge, target_sha)?
        else {
            tx.commit()?;
            return Ok(ReviewHoldSettlement::NoBatch);
        };
        if !matches!(batch.status, ReviewBatchStatus::Completed | ReviewBatchStatus::Failed) {
            tx.commit()?;
            return Ok(ReviewHoldSettlement::AwaitingBatch { batch_id: batch.id });
        }
        let now = now_string();
        let mut pending = PendingEvents::new();
        let released = release_held_revision_after_terminal_batch_in_tx(&tx, &cycle_root_id, target_sha, &now)?;
        for released_id in &released {
            crate::cascade_dependents_after_prereq_status_change(&mut pending, &tx, released_id, "in_review", &now)?;
        }
        if !released.is_empty() {
            let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                &tx,
                &mut pending,
                &cycle_root_id,
                "review_hold_released",
                Some(target_sha),
            )?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(if released.iter().any(|id| id == revision_id) {
            ReviewHoldSettlement::Released {
                batch_id: batch.id,
                batch_status: batch.status,
            }
        } else {
            ReviewHoldSettlement::NotHeld
        })
    }

    /// Release the review hold on `work_item_id` and cascade `in_review` to the
    /// items waiting on it, in one transaction.
    ///
    /// With `verdict_source_id` the release requires that item's newest
    /// reviewer run to have recorded a review result (via
    /// [`Self::advance_pending_review_task_to_in_review_with_verdict_source_in_tx`]);
    /// without it the decision not to review is itself the justification (via
    /// [`Self::advance_held_pending_review_task_to_in_review_in_tx`]). Returns
    /// whether the item moved to `in_review`.
    ///
    /// Both [`Self::advance_held_pending_review_task_to_in_review`] and
    /// [`Self::advance_pending_review_task_to_in_review_with_verdict_source`]
    /// delegate here so every hold release atomically cascades to revisions
    /// queued behind the released one.
    pub fn release_review_hold(&self, work_item_id: &str, verdict_source_id: Option<&str>) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let released = match verdict_source_id {
            Some(source) => Self::advance_pending_review_task_to_in_review_with_verdict_source_in_tx(
                &tx,
                work_item_id,
                source,
                &now,
            )?,
            None => Self::advance_held_pending_review_task_to_in_review_in_tx(&tx, work_item_id, &now)?,
        };
        let mut pending = PendingEvents::new();
        if released {
            crate::cascade_dependents_after_prereq_status_change(&mut pending, &tx, work_item_id, "in_review", &now)?;
            let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                &tx,
                &mut pending,
                work_item_id,
                "review_hold_released",
                None,
            )?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(released)
    }

    /// Currently reserved review-pool units `(pre_merge, post_merge)` for
    /// live cycle roots. Used by the merge poller to sample the
    /// `review_pool.reserved_units` gauge.
    pub fn review_pool_reserved_units(&self) -> Result<(i64, i64)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let pre = crate::review_batch_solo::reserved_pre_merge_units_in_tx(&tx)?;
        let post = reserved_batch_count_in_tx(&tx, ReviewBatchPhase::PostMerge)? * POST_MERGE_BATCH_RESERVATION_UNITS;
        Ok((pre, post))
    }

    /// Atomically create an immutable pre-merge batch and the two ready leaf
    /// executions from the persisted reviewer pair. The durable member policy,
    /// rather than the reviewed row's driver or model, controls every later
    /// spawn and retry. Changing the pair affects newly dispatched batches
    /// only; a batch already collecting keeps its persisted members.
    pub fn create_pre_merge_review_batch(
        &self,
        input: ReviewBatchCreateInput,
        repo_remote_url: &str,
    ) -> Result<ReviewBatchDispatch> {
        self.create_pre_merge_review_batch_for_pool(
            input,
            repo_remote_url,
            boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
        )
    }

    /// Like [`Self::create_pre_merge_review_batch`], admitting against
    /// `review_pool_size` rather than the compile-time default.
    pub fn create_pre_merge_review_batch_for_pool(
        &self,
        input: ReviewBatchCreateInput,
        repo_remote_url: &str,
        review_pool_size: usize,
    ) -> Result<ReviewBatchDispatch> {
        self.dispatch_pre_merge_review_batch(input, Some(repo_remote_url), review_pool_size, false, false, false)
    }

    /// Replace a pre-merge batch that failed before any reviewer started.
    /// Admission is the automatic kind (focus holds and capacity defer it),
    /// but the automatic generation budget does not apply: those failures say
    /// nothing about the PR, and the dispatch-failure recovery sweep's churn
    /// guard bounds the retries instead.
    pub fn recover_pre_merge_review_batch_for_pool(
        &self,
        input: ReviewBatchCreateInput,
        repo_remote_url: &str,
        review_pool_size: usize,
    ) -> Result<ReviewBatchDispatch> {
        self.dispatch_pre_merge_review_batch(input, Some(repo_remote_url), review_pool_size, false, true, false)
    }

    /// An explicit review start can mint a new generation after a terminal
    /// batch, irrespective of automatic redundancy gates. Capacity remains
    /// mandatory.
    pub fn request_pre_merge_review_batch_for_pool(
        &self,
        input: ReviewBatchCreateInput,
        review_pool_size: usize,
    ) -> Result<ReviewBatchDispatch> {
        self.dispatch_pre_merge_review_batch(input, None, review_pool_size, true, false, false)
    }

    /// Background delta reviews may retry terminal generations without user-launch side effects.
    /// Their caller owns the durable retry budget.
    pub fn request_delta_review_batch_for_pool(
        &self,
        input: ReviewBatchCreateInput,
        review_pool_size: usize,
    ) -> Result<ReviewBatchDispatch> {
        self.dispatch_pre_merge_review_batch(input, None, review_pool_size, false, false, true)
    }

    fn dispatch_pre_merge_review_batch(
        &self,
        mut input: ReviewBatchCreateInput,
        repo_remote_url: Option<&str>,
        review_pool_size: usize,
        explicit: bool,
        recovery: bool,
        delta: bool,
    ) -> Result<ReviewBatchDispatch> {
        if input.phase != ReviewBatchPhase::PreMerge {
            bail!("leaf reviewer dispatch only supports pre_merge batches");
        }
        // Free reservations that cannot dispatch under the current focus or
        // all-spawns pause *before* the capacity check, so an in-focus (or
        // unpaused) candidate is not starved by never-started out-of-scope
        // batches. Own transaction so abandoned member executions publish
        // terminal events even when this call later defers.
        if let Err(err) = self.release_unstartable_pre_merge_review_reservations() {
            tracing::warn!(
                ?err,
                "review admission: reservation cleanup failed; checking capacity anyway"
            );
        }
        if let Err(err) = self.reconcile_review_batches_for_quota_for_pool(review_pool_size) {
            tracing::warn!(
                ?err,
                "review admission: driver-refusal batch reconciliation failed; checking capacity anyway"
            );
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if crate::parking::is_parked(&tx, &input.cycle_root_id)? {
            bail!(
                "cannot review {}: item is parked; un-park it first",
                input.cycle_root_id
            );
        }
        if explicit {
            let task = crate::query_task(&tx, &input.cycle_root_id)?
                .filter(|task| task.deleted_at.is_none())
                .ok_or_else(|| anyhow::anyhow!("unknown task: {}", input.cycle_root_id))?;
            if task.status.is_terminal() {
                bail!("cannot review {}: task is `{}`", task.id, task.status);
            }
            if task.pr_url.as_deref() != Some(input.pr_url.as_str()) {
                bail!("cannot review {}: task PR changed while fetching metadata", task.id);
            }
        }
        if explicit {
            crate::dispatch_focus::record_explicit_launch_on(&tx, &input.cycle_root_id)?;
        }
        // Every outcome below that commits leaves the revision findable by
        // the head it is held for, including a deferral that creates nothing.
        if let Some(revision_id) = input.legacy_task_id.as_deref() {
            record_awaited_review_head_in_tx(&tx, revision_id, &input.target_sha)?;
        }
        let mut generation = 1;
        let mut explicit_origin = explicit;
        if let Some(batch) = review_batch_for_target_in(&tx, &input.cycle_root_id, input.phase, &input.target_sha)? {
            let remint = if explicit || delta {
                matches!(batch.status, ReviewBatchStatus::Completed | ReviewBatchStatus::Failed)
            } else {
                failed_batch_is_remintable_in(&tx, &batch, !recovery)?
            };
            if !remint {
                let executions = batch_executions_in_tx(&tx, &batch.id)?;
                tx.commit()?;
                return Ok(ReviewBatchDispatch::ExistingBatch { batch, executions });
            }
            // Batch completion can precede reviewer teardown. Wait for all
            // member executions to settle before admitting another
            // generation, so a superseded generation's reviewer never
            // overlaps the generation that replaces it at the same target.
            // The dispatch guard admits reviewer pairs across batches of one
            // cycle root (see `are_admissible_concurrent_review_batch_pair`),
            // so this wait is an ordering choice, not a guard workaround.
            let executions = batch_executions_in_tx(&tx, &batch.id)?;
            let unsettled = executions.iter().find(|execution| !execution.status.is_terminal());
            if let Some(execution) = unsettled {
                if explicit {
                    bail!(
                        "cannot mint generation {} for {}: superseded batch {} still owns \
                         unsettled execution {} ({}); the prior batch's reviewer is still tearing down; retry once it settles",
                        batch.generation + 1,
                        input.cycle_root_id,
                        batch.id,
                        execution.id,
                        execution.status,
                    );
                }
                // Automatic path: not an error, just not yet. The caller
                // sees the failed batch and the deferred-admission sweep
                // retries on its next pass once the straggler settles.
                tx.commit()?;
                return Ok(ReviewBatchDispatch::ExistingBatch { batch, executions });
            }
            generation = batch.generation + 1;
            explicit_origin |= batch.explicit;
            // The next generation reviews the same push. A re-mint requested
            // for the root (the deferred-admission sweep's readmission arm, or
            // an explicit start) names no revision, so carry the producer
            // over: its focus admission and its brief still apply.
            if input.legacy_task_id.is_none() {
                input.legacy_task_id = batch.producing_work_item_id.clone();
            }
        }
        if delta && crate::query_live_execution_for_work_item(&tx, &input.cycle_root_id)?.is_some() {
            tx.commit()?;
            return Ok(ReviewBatchDispatch::AdmissionDeferred);
        }
        if explicit && let Some(live) = crate::query_live_execution_for_work_item(&tx, &input.cycle_root_id)? {
            bail!(
                "cannot review {}: execution {} ({}) is already live",
                input.cycle_root_id,
                live.id,
                live.kind
            );
        }
        if let Some(execution) = existing_nonterminal_pr_review_execution(&tx, &input.cycle_root_id)? {
            // `existing_nonterminal_pr_review_execution` cannot itself tell a
            // batch leaf apart from a genuine legacy single reviewer — both
            // are non-terminal `pr_review` executions on the same work item.
            // A leaf from a different (now-stale) target, or a fresh retry
            // execution inserted by `retry_dead_review_batch_member`, must
            // never be misread as "legacy reviewer owns this target": that
            // would silently suppress batch creation for the new target.
            let is_batch_leaf: Option<()> = tx
                .query_row(
                    "SELECT 1 FROM pr_review_batch_members WHERE execution_id = ?1",
                    params![execution.id],
                    |_| Ok(()),
                )
                .optional()?;
            if is_batch_leaf.is_none() {
                if explicit {
                    bail!(
                        "cannot start review batch: legacy reviewer {} is still active",
                        execution.id
                    );
                }
                tx.commit()?;
                return Ok(ReviewBatchDispatch::LegacyExecution(Box::new(execution)));
            }
        }
        // Checked here — after ExistingBatch/LegacyExecution, before the
        // admission gate — rather than by the caller ahead of this whole
        // call. A batch still live for this exact target (leaves still
        // running, quorum pending) already has an informative leaf verdict
        // as soon as its first leaf settles; testing "already reviewed"
        // ahead of the ExistingBatch check would misreport that live batch
        // as AlreadyReviewed ("this head is settled") while quorum is still
        // outstanding. Checked inside this transaction so it sees the same
        // snapshot the ExistingBatch/LegacyExecution reads above did.
        // A requested review keeps its origin through automatic retries.
        let suppress_skip = !explicit_origin && crate::review_skip_policy::enabled(&tx)?;
        let merge_request_authorizes = !explicit
            && !delta
            && crate::merge_request_review_policy::authorizes_head_review_in_tx(
                &tx,
                &input.cycle_root_id,
                Some(&input.target_sha),
            )?;
        let skip_blocks = |tx: &Transaction<'_>, work_item_id: &str, target_sha: &str| -> Result<bool> {
            if !suppress_skip {
                return Ok(false);
            }
            if merge_request_authorizes {
                WorkDb::noop_skip_recorded_at_head_in_tx(tx, work_item_id, target_sha)
            } else {
                WorkDb::skip_recorded_at_head_in_tx(tx, work_item_id, target_sha)
            }
        };
        let already_reviewed = !explicit
            && !delta
            && (WorkDb::already_reviewed_at_head_in_tx(&tx, &input.cycle_root_id, &input.target_sha)?
                || skip_blocks(&tx, &input.cycle_root_id, &input.target_sha)?
                || match &input.legacy_task_id {
                    Some(task_id) => {
                        WorkDb::already_reviewed_at_head_in_tx(&tx, task_id, &input.target_sha)?
                            || skip_blocks(&tx, task_id, &input.target_sha)?
                    }
                    None => false,
                });
        if already_reviewed {
            tx.commit()?;
            return Ok(ReviewBatchDispatch::AlreadyReviewed);
        }
        // Explicit starts skip the hold because admission records launch
        // intent, which lets their members dispatch through focus on their
        // own; the hold only defers automatic admission.
        if !explicit
            && pre_merge_dispatch_hold_on(&tx, &input.cycle_root_id, input.legacy_task_id.as_deref())?.is_some()
        {
            tx.commit()?;
            return Ok(ReviewBatchDispatch::AdmissionDeferred);
        }
        let units_needed = if input.single_reviewer_light {
            crate::review_batch_solo::SOLO_PRE_MERGE_BATCH_RESERVATION_UNITS
        } else {
            PRE_MERGE_BATCH_RESERVATION_UNITS
        };
        if !can_admit_review_batch_for_units_in_tx(
            &tx,
            ReviewBatchPhase::PreMerge,
            units_needed,
            reservation_capacity(review_pool_size),
        )? {
            if explicit {
                bail!(
                    "cannot start review batch: review-pool reservation capacity exhausted \
                     (requires {units_needed} unit(s))"
                );
            }
            // Read-only so far — nothing to roll back. The caller must hold
            // the producing task pending review rather than treat this as a
            // legacy fallback; the deferred-admission sweep retries once an
            // existing batch completes and frees its reservation.
            tx.commit()?;
            return Ok(ReviewBatchDispatch::AdmissionDeferred);
        }
        let repo_remote_url = match repo_remote_url {
            Some(repo) => repo.to_owned(),
            None => crate::resolve_repo_for_work_item(&tx, &input.cycle_root_id)?
                .ok_or_else(|| anyhow::anyhow!("cannot start review batch: repository is unresolved"))?,
        };
        // Light single-reviewer batches resolve independently, so the configured
        // pair is only loaded (and validated) for full two-reviewer batches.
        let pair = if input.single_reviewer_light {
            None
        } else {
            Some(crate::review_drivers::load_review_drivers_conn(&tx)?)
        };
        let member_count = pair.as_ref().map_or(1, |pair| pair.drivers.len());
        let executions = (0..member_count)
            .map(|_| {
                insert_execution(
                    &tx,
                    CreateExecutionInput::builder()
                        .work_item_id(input.cycle_root_id.clone())
                        .kind(ExecutionKind::PrReview)
                        .status(ExecutionStatus::Ready)
                        .repo_remote_url(repo_remote_url.clone())
                        .build(),
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let execution_ids = executions
            .iter()
            .map(|execution| execution.id.clone())
            .collect::<Vec<_>>();
        let members = match &pair {
            None => {
                let registry = boss_engine_driver::DriverRegistry::default();
                vec![crate::review_batch_solo::solo_pre_merge_member_input(
                    &registry,
                    execution_ids[0].clone(),
                )?]
            }
            Some(pair) => leaf_member_inputs(&input.classification, &execution_ids, pair)?,
        };
        let (batch, _) = create_review_batch_in_tx(&tx, input, &members, generation, explicit_origin)?;
        let mut pending = PendingEvents::new();
        crate::review_batch_quota::reconcile_single_review_batch_for_quota_in_tx(&tx, &batch.id, &mut pending)?;
        let batch = review_batch_by_id_in(&tx, &batch.id)?.unwrap_or(batch);
        resolve_admission_deferred_attention_for_cycle_in_tx(&tx, &batch.cycle_root_id, &batch.target_sha)?;
        if merge_request_authorizes {
            resolve_cycle_bound_attention_for_cycle_in_tx(&tx, &batch.cycle_root_id)?;
        }
        if explicit {
            crate::resolve_attention_kind_in_tx(&tx, &batch.cycle_root_id, crate::CHURN_GUARD_PARKED_ATTENTION_KIND)?;
        }
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(ReviewBatchDispatch::Created { batch, executions })
    }

    /// Atomically create an immutable post-merge batch and its single ready
    /// `PostMergeReviewer` execution, keyed on the merge commit SHA
    /// (`target_sha == merge_sha`, enforced by [`validate_batch_input`]).
    ///
    /// Idempotent like [`Self::create_pre_merge_review_batch`]: the
    /// `(cycle_root_id, phase, target_sha, generation)` uniqueness check runs
    /// first. The schema pins post-merge batches to generation 1 with
    /// `CHECK (phase = 'pre_merge' OR generation = 1)`, so a caller that races
    /// or retries the merge-poller's eligibility check gets back the existing
    /// batch rather than a duplicate. Unlike the
    /// pre-merge path there is no legacy single-reviewer mode to fall back
    /// to and no three-way fan-out — one member is the whole batch.
    pub fn create_post_merge_review_batch(
        &self,
        input: ReviewBatchCreateInput,
        repo_remote_url: &str,
    ) -> Result<ReviewBatchDispatch> {
        if input.phase != ReviewBatchPhase::PostMerge {
            bail!("post-merge reviewer dispatch only supports post_merge batches");
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(batch) = review_batch_for_target_in(&tx, &input.cycle_root_id, input.phase, &input.target_sha)? {
            let executions = batch_executions_in_tx(&tx, &batch.id)?;
            tx.commit()?;
            return Ok(ReviewBatchDispatch::ExistingBatch { batch, executions });
        }
        if !can_admit_review_batch_in_tx(
            &tx,
            ReviewBatchPhase::PostMerge,
            reservation_capacity(boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE),
        )? {
            tx.commit()?;
            return Ok(ReviewBatchDispatch::AdmissionDeferred);
        }
        let execution = insert_execution(
            &tx,
            CreateExecutionInput::builder()
                .work_item_id(input.cycle_root_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(repo_remote_url)
                .build(),
        )?;
        let registry = boss_engine_driver::DriverRegistry::default();
        let member = post_merge_member_input(&registry, execution.id.clone())?;
        let (batch, _) = create_review_batch_in_tx(&tx, input, std::slice::from_ref(&member), 1, false)?;
        let mut pending = PendingEvents::new();
        crate::review_batch_quota::reconcile_single_review_batch_for_quota_in_tx(&tx, &batch.id, &mut pending)?;
        let batch = review_batch_by_id_in(&tx, &batch.id)?.unwrap_or(batch);
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(ReviewBatchDispatch::Created {
            batch,
            executions: vec![execution],
        })
    }

    /// Look up a batch by its durable id.
    pub fn review_batch(&self, batch_id: &str) -> Result<Option<ReviewBatch>> {
        let conn = self.connect()?;
        review_batch_by_id_in(&conn, batch_id)
    }

    /// Look up the latest generation for an immutable target.
    pub fn review_batch_for_target(
        &self,
        cycle_root_id: &str,
        phase: ReviewBatchPhase,
        target_sha: &str,
    ) -> Result<Option<ReviewBatch>> {
        let conn = self.connect()?;
        review_batch_for_target_in(&conn, cycle_root_id, phase, target_sha)
    }

    /// Whether `cycle_root_id` currently has a reservation-holding pre-merge
    /// batch (`collecting` / `supervising` / `applying`).
    pub fn has_live_pre_merge_review_batch(&self, cycle_root_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        has_live_pre_merge_review_batch_in(&conn, cycle_root_id)
    }

    /// Resolve `task_id` to the review-cycle root that owns its PR.
    ///
    /// A revision task is never its own cycle root: all of a chain's review
    /// batches are filed under the chain root's id, so a caller that passes
    /// a revision id straight to [`Self::review_batches_for_cycle_root`]
    /// gets an empty result even when the chain root holds a full batch
    /// history. Callers that accept an arbitrary work-item id (e.g.
    /// `bossctl review batches`) must resolve through here first.
    pub fn resolve_review_cycle_root(&self, task_id: &str) -> Result<String> {
        let conn = self.connect()?;
        crate::chain_helpers::chain_root(&conn, task_id)
    }

    /// Whether a pre-merge review batch of `cycle_root_id` owns review
    /// recovery (see [`pre_merge_batch_owns_review_recovery_sql`]). The
    /// recovery sweep and the board's review-readiness projection read the
    /// same predicate.
    pub fn pre_merge_batch_owns_review_recovery(&self, cycle_root_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let sql = format!("SELECT {}", pre_merge_batch_owns_review_recovery_sql("?1"));
        Ok(conn.query_row(&sql, params![cycle_root_id], |row| row.get(0))?)
    }

    /// Return all persisted batches for a review cycle root, newest first.
    pub fn review_batches_for_cycle_root(&self, cycle_root_id: &str) -> Result<Vec<ReviewBatch>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_BATCH_COLUMNS} FROM pr_review_batches \
             WHERE cycle_root_id = ?1 ORDER BY created_at DESC, generation DESC, id DESC"
        ))?;
        Ok(statement
            .query_map(params![cycle_root_id], map_review_batch)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_live_review_batches(&self, limit: i64) -> Result<Vec<ReviewBatch>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare(&format!(
            "SELECT {REVIEW_BATCH_COLUMNS} FROM pr_review_batches \
             WHERE status NOT IN ('completed', 'failed') ORDER BY created_at ASC, id ASC LIMIT ?1"
        ))?;
        Ok(statement
            .query_map(params![limit], map_review_batch)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Return every role-specific attempt in deterministic role/attempt order.
    pub fn review_batch_members(&self, batch_id: &str) -> Result<Vec<ReviewBatchMember>> {
        let conn = self.connect()?;
        review_batch_members_in(&conn, batch_id)
    }

    /// Stamp the live family onto a pending review member so history and
    /// launch records agree on the model that will actually run. Compose is
    /// the launch, so this is allowed after `start_execution_run` has already
    /// set `started_at`.
    pub fn record_unstarted_review_member_resolved_model(&self, member_id: &str, resolved_model: &str) -> Result<()> {
        let now = now_string();
        self.connect()?.execute(
            "UPDATE pr_review_batch_members SET resolved_model = ?2, updated_at = ?3
             WHERE id = ?1 AND status = 'pending' AND resolved_model != ?2",
            params![member_id, resolved_model, now],
        )?;
        Ok(())
    }

    /// Advance a batch past `collecting`/`supervising` if its members have
    /// settled enough to decide the next step. See
    /// [`try_advance_review_batch_quorum_in_tx`] for the state machine. Opens
    /// its own transaction — callers that already hold one (e.g.
    /// `apply_review_report`, `retry_dead_review_batch_member`) must call the
    /// `_in_tx` function directly instead, since `WorkDb::connect` guards a
    /// single shared connection and a nested transaction would deadlock.
    pub fn try_advance_review_batch_quorum(&self, batch_id: &str) -> Result<ReviewBatchQuorumOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let registry = boss_engine_driver::DriverRegistry::default();
        let mut pending = PendingEvents::new();
        let outcome = try_advance_review_batch_quorum_in_tx(&tx, batch_id, &registry, &mut pending)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(outcome)
    }

    /// Return the member that owns an execution, when that execution belongs
    /// to a persisted batch.
    pub fn review_batch_member_for_execution(&self, execution_id: &str) -> Result<Option<ReviewBatchMember>> {
        let conn = self.connect()?;
        member_for_execution_in(&conn, execution_id)
    }

    /// True when `execution_id` is a member of a `post_merge` phase review
    /// batch. A post-merge batch's cycle root is `done` by construction
    /// (the merge poller creates the batch in the same pass that marks the
    /// root merged), so callers use this to exempt a live post-merge
    /// reviewer from "cycle root is done/archived" reap heuristics that are
    /// correct for every other execution bound to that root.
    pub fn is_post_merge_review_batch_member(&self, execution_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let phase: Option<String> = conn
            .query_row(
                "SELECT b.phase
                 FROM pr_review_batch_members m
                 JOIN pr_review_batches b ON b.id = m.batch_id
                 WHERE m.execution_id = ?1",
                params![execution_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(phase.as_deref() == Some(ReviewBatchPhase::PostMerge.as_str()))
    }

    /// Record a batch member that stopped without submitting its required
    /// review-report proposal. This is intentionally a member failure rather
    /// than a transcript-recovery attempt: the proposal ledger is the only
    /// authoritative report-delivery channel for batch reviews.
    ///
    /// Returns `true` when a pending/running member transitioned to failed;
    /// a previously reported or failed member is left untouched.
    pub fn fail_review_batch_member_for_execution(&self, execution_id: &str) -> Result<bool> {
        let now = now_string();
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE pr_review_batch_members
             SET status = ?1, terminal_at = ?2, updated_at = ?2
             WHERE execution_id = ?3 AND status IN ('pending', 'running')",
            params![ReviewBatchMemberStatus::Failed.as_str(), now, execution_id],
        )?;
        Ok(changed > 0)
    }

    /// Recompute the durable reported-plus-live alarm before a recovery
    /// sweep. Kept separate from read-shaped candidate queries so callers
    /// cannot accidentally mutate attention state while listing rows.
    pub fn sweep_reported_live_review_batch_members(&self) -> Result<()> {
        let mut conn = self.connect()?;
        file_reported_live_review_batch_member_attentions(&mut conn)
    }

    /// True only when two executions are read-only reviewer roles of
    /// persisted pre-merge batches under the SAME cycle root. This narrowly
    /// relaxes the ordinary same-work-item double-spawn guard for review
    /// work while keeping it intact for everything else.
    ///
    /// Admissible pairs:
    /// - leaf/leaf and leaf/supervisor of one batch (leaf fan-out, plus the
    ///   supervisor that consumes those leaf reports);
    /// - ANY two reviewer roles of two DIFFERENT batches of the same cycle
    ///   root — e.g. a new head's leaf reviewers against the previous
    ///   head's still-running supervisor. Each batch reviews its own frozen
    ///   `target_sha` in its own cube lease and writes nothing to the PR,
    ///   so the two never contend. Rejecting that pair would abandon the
    ///   new head's leaves at dispatch while the previous head's supervisor
    ///   is live, burn their one retry against it, and leave the current
    ///   head with a batch only the inert-batch reaper could settle (mono
    ///   PR #3110).
    ///
    /// Rejected: two supervisors of one batch (a retry overlapping its own
    /// live predecessor is a genuine duplicate), any pair spanning two cycle
    /// roots, any post-merge member, and any execution with no member row.
    pub fn are_admissible_concurrent_review_batch_pair(
        &self,
        execution_id: &str,
        other_execution_id: &str,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let found = conn
            .query_row(
                "SELECT 1
                 FROM pr_review_batch_members current
                 JOIN pr_review_batches current_batch ON current_batch.id = current.batch_id
                 JOIN pr_review_batch_members other ON other.execution_id = ?2
                 JOIN pr_review_batches other_batch ON other_batch.id = other.batch_id
                 WHERE current.execution_id = ?1
                   AND current_batch.phase = 'pre_merge'
                   AND other_batch.phase = 'pre_merge'
                   AND current_batch.cycle_root_id = other_batch.cycle_root_id
                   AND current.role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor')
                   AND other.role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor')
                   AND (current.batch_id != other.batch_id
                        OR current.role != 'supervisor'
                        OR other.role != 'supervisor')",
                params![execution_id, other_execution_id],
                |_| Ok(()),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// List each failed-in-place leaf or supervisor independently. Unlike the
    /// legacy candidate query, this is not collapsed to one row per work item:
    /// three leaf roles (and the supervisor) may validly fail or recover in
    /// parallel.
    ///
    /// `member.status` includes `'failed'` alongside `'pending'`/`'running'`
    /// because `finalize_review_batch_member` already stamps a member
    /// `'failed'` (and completes its execution) when its worker stops
    /// without submitting a review-report/review-verdict proposal — that is
    /// the designed main path this recovery sweep exists to retry by role.
    /// Excluding `'failed'` here would leave only the narrower host-death
    /// case (a member still `'pending'`/`'running'` whose execution died
    /// without a Stop hook) ever recovered.
    ///
    /// Leaves are filtered to `attempt < 2` so an exhausted role is listed
    /// at most once — otherwise it would keep costing a `gh pr view` probe
    /// on every sweep for the remaining life of the PR. The supervisor is
    /// not filtered that way: its last attempt can die without Stop ever
    /// firing (`pending`/`running` at `attempt >= 2`), and the recovery
    /// sweep is the only durable hook that will then fail the batch. A
    /// single-reviewer batch's sole reviewer is listed at any
    /// attempt for the same reason: the batch has no supervisor, so its
    /// exhausted attempt is the only thing that can fail the batch; this
    /// extra arm is deliberate, not an accident. Once
    /// the batch is `failed` it drops out via `batch.status NOT IN (...)`.
    pub fn list_dead_review_batch_member_candidates(&self) -> Result<Vec<DeadPrReviewCandidate>> {
        let conn = self.connect()?;
        let unproductive_completed = crate::review_verdicts::unproductive_completed_pr_review_sql();
        let upkeep = crate::parking::upkeep_eligible_task_sql("task");
        // A refused start is held, not dead: the role resumes only after the hold clears.
        let not_held = crate::dispatch_helpers::not_positioning_held_sql("task");
        let sql = format!(
            "SELECT we.work_item_id, we.id, we.status
             FROM pr_review_batch_members member
             JOIN pr_review_batches batch ON batch.id = member.batch_id
             JOIN work_executions we ON we.id = member.execution_id
             JOIN tasks task ON task.id = we.work_item_id
             WHERE batch.phase = 'pre_merge'
               AND {upkeep}
               AND {not_held}
               AND (
                   (
                     member.role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer')
                     AND member.attempt < 2
                   )
                   OR (batch.single_reviewer != 0 AND member.role IN ('claude_reviewer', 'agy_reviewer'))
                   OR member.role = 'supervisor'
               )
               AND member.status IN ('pending', 'running', 'failed')
               AND NOT EXISTS (
                   SELECT 1 FROM pr_review_batch_members retry
                   WHERE retry.batch_id = member.batch_id
                     AND (batch.single_reviewer != 0 OR retry.role = member.role)
                     AND retry.attempt = member.attempt + 1
               )
               AND batch.status NOT IN ('completed', 'failed')
               AND task.deleted_at IS NULL AND task.status NOT IN ('done', 'archived')
               AND (we.status IN ('orphaned', 'abandoned', 'failed', 'cancelled') OR {unproductive_completed})
             ORDER BY task.updated_at ASC, we.id ASC"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            let status: String = row.get(2)?;
            Ok(DeadPrReviewCandidate {
                work_item_id: row.get(0)?,
                execution_id: row.get(1)?,
                execution_status: status
                    .parse()
                    .map_err(|error: String| rusqlite::Error::FromSqlConversionFailure(2, Type::Text, error.into()))?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// List each dead `PostMergeReviewer` member — the post-merge analogue
    /// of [`Self::list_dead_review_batch_member_candidates`], with two load-
    /// bearing differences: `batch.phase = 'post_merge'` rather than
    /// `'pre_merge'` (retried by `pr_review_recovery::run_one_pass`'s
    /// dedicated post-merge loop rather than the pre-merge one), and no
    /// `task.status NOT IN ('done', 'archived')` guard — a post-merge
    /// batch's owning task is *expected* to already be `done`, since the
    /// review only exists because the PR merged. Filtered to `attempt < 2`
    /// for the same reason as a leaf: an exhausted role is listed at most
    /// once rather than costing a lookup on every sweep for the remaining
    /// life of the (already-closed) work item.
    pub fn list_dead_post_merge_review_batch_member_candidates(&self) -> Result<Vec<DeadPrReviewCandidate>> {
        let conn = self.connect()?;
        let unproductive_completed = crate::review_verdicts::unproductive_completed_pr_review_sql();
        let sql = format!(
            "SELECT we.work_item_id, we.id, we.status
             FROM pr_review_batch_members member
             JOIN pr_review_batches batch ON batch.id = member.batch_id
             JOIN work_executions we ON we.id = member.execution_id
             JOIN tasks task ON task.id = we.work_item_id
             WHERE batch.phase = 'post_merge'
               AND member.role = 'post_merge_reviewer'
               AND member.attempt < 2
               AND member.status IN ('pending', 'running', 'failed')
               AND NOT EXISTS (
                   SELECT 1 FROM pr_review_batch_members retry
                   WHERE retry.batch_id = member.batch_id
                     AND retry.role = member.role
                     AND retry.attempt = member.attempt + 1
               )
               AND batch.status NOT IN ('completed', 'failed')
               AND task.deleted_at IS NULL
               AND (we.status IN ('orphaned', 'abandoned', 'failed', 'cancelled') OR {unproductive_completed})
             ORDER BY task.updated_at ASC, we.id ASC"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([], |row| {
            let status: String = row.get(2)?;
            Ok(DeadPrReviewCandidate {
                work_item_id: row.get(0)?,
                execution_id: row.get(1)?,
                execution_status: status
                    .parse()
                    .map_err(|error: String| rusqlite::Error::FromSqlConversionFailure(2, Type::Text, error.into()))?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Mark a dead leaf or supervisor attempt failed and create its one
    /// role-scoped retry. Attempts at two are terminal for this recovery
    /// path: the member is stamped failed and quorum is advanced, which for
    /// a supervisor (or a leaf that just made quorum decidable as
    /// insufficient) fails the batch with attention. No sibling role is
    /// touched and no legacy single-review execution is ever inserted.
    pub fn retry_dead_review_batch_member(&self, execution_id: &str) -> Result<RetryDeadReviewBatchMember> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let member = member_for_execution_in(&tx, execution_id)?;
        let Some(member) = member else {
            tx.commit()?;
            return Ok(RetryDeadReviewBatchMember::NotRetried);
        };
        // Recheck inside the transaction: a refusal recorded since the candidate
        // scan holds the item, and the replacement waits for the hold to clear.
        let work_item_id =
            crate::query_ensure::RequireRow::require(query_execution(&tx, execution_id), "execution", execution_id)?
                .work_item_id;
        if crate::dispatch_helpers::positioning_hold_active(&tx, &work_item_id)? {
            tx.commit()?;
            return Ok(RetryDeadReviewBatchMember::NotRetried);
        }
        if !retryable_batch_member_role(member.role) {
            tx.commit()?;
            return Ok(RetryDeadReviewBatchMember::NotRetried);
        }
        let now = now_string();
        tx.execute(
            "UPDATE pr_review_batch_members SET status = 'failed', terminal_at = ?1, updated_at = ?1
             WHERE id = ?2 AND status IN ('pending', 'running')",
            params![now, member.id],
        )?;
        if member.attempt >= 2 {
            // This role has now permanently settled failed (no more
            // retries) — the exact moment the quorum decision for this
            // batch can change, so check it before committing rather than
            // waiting for some other hook to notice.
            let registry = boss_engine_driver::DriverRegistry::default();
            let mut pending = PendingEvents::new();
            let outcome = try_advance_review_batch_quorum_in_tx(&tx, &member.batch_id, &registry, &mut pending)?;
            commit_and_publish(tx, pending, &self.event_bus)?;
            return Ok(match outcome {
                ReviewBatchQuorumOutcome::InsufficientQuorum => RetryDeadReviewBatchMember::BatchFailed,
                _ => RetryDeadReviewBatchMember::NotRetried,
            });
        }
        let retry_exists: Option<()> = tx
            .query_row(
                "SELECT 1 FROM pr_review_batch_members member JOIN pr_review_batches batch ON batch.id = member.batch_id
                 WHERE member.batch_id = ?1 AND (batch.single_reviewer != 0 OR member.role = ?2) AND member.attempt = ?3",
                params![member.batch_id, member.role.as_str(), member.attempt + 1],
                |_| Ok(()),
            )
            .optional()?;
        if retry_exists.is_some() {
            tx.commit()?;
            return Ok(RetryDeadReviewBatchMember::NotRetried);
        }
        let dead = query_execution(&tx, execution_id)?
            .ok_or_else(|| anyhow::anyhow!("review batch member references missing execution {execution_id}"))?;
        let retry = insert_execution(
            &tx,
            CreateExecutionInput::builder()
                .work_item_id(dead.work_item_id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(dead.repo_remote_url)
                .build(),
        )?;
        let single_reviewer = review_batch_by_id_in(&tx, &member.batch_id)?.is_some_and(|batch| batch.single_reviewer);
        let retry_model = boss_engine_driver::live_agy_review_member_model(
            member.requested_driver.as_str(),
            member.role,
            single_reviewer,
        )
        .map(str::to_owned)
        .unwrap_or_else(|| member.resolved_model.clone());
        let member_input = ReviewBatchMemberCreateInput::builder()
            .attempt(member.attempt + 1)
            .provider_effort(member.provider_effort)
            .requested_driver(member.requested_driver)
            .resolved_model(retry_model)
            .role(member.role)
            .status(ReviewBatchMemberStatus::Pending)
            .execution_id(retry.id.clone())
            .build();
        insert_batch_member_in_tx(&tx, &member.batch_id, &member_input, &now)?;
        let mut pending = PendingEvents::new();
        crate::review_batch_quota::reconcile_single_review_batch_for_quota_in_tx(&tx, &member.batch_id, &mut pending)?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(RetryDeadReviewBatchMember::Retried(Box::new(retry)))
    }

    /// Fail a supervising batch whose supervisor died after the PR head
    /// moved off the frozen `target_sha`. The existing leaf reports are for
    /// the original SHA and must not be collated against a different head;
    /// a later review cycle owns the new SHA. Returns `true` when this
    /// call itself moved the batch to `failed`.
    pub fn fail_review_batch_for_moved_head(&self, execution_id: &str, live_head_sha: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let member = member_for_execution_in(&tx, execution_id)?;
        let Some(member) = member else {
            tx.commit()?;
            return Ok(false);
        };
        if member.role != ReviewBatchMemberRole::Supervisor {
            tx.commit()?;
            return Ok(false);
        }
        let Some(batch) = review_batch_by_id_in(&tx, &member.batch_id)? else {
            tx.commit()?;
            return Ok(false);
        };
        if batch.status != ReviewBatchStatus::Supervising || live_head_sha == batch.target_sha {
            tx.commit()?;
            return Ok(false);
        }
        let now = now_string();
        tx.execute(
            "UPDATE pr_review_batch_members SET status = 'failed', terminal_at = ?1, updated_at = ?1
             WHERE id = ?2 AND status IN ('pending', 'running')",
            params![now, member.id],
        )?;
        let mut pending = PendingEvents::new();
        fail_review_batch_with_attention(
            &mut pending,
            &tx,
            &batch,
            &now,
            "Automated reviewer: PR head moved before supervisor could consolidate",
            format!(
                "The consolidating supervisor for {} (batch `{}`) died before producing a \
                 verdict, but the PR head has moved from `{}` to `{live_head_sha}`. The \
                 existing leaf reports are for the original target and must not be \
                 consolidated against a different head. The batch has been failed rather \
                 than retried.",
                batch.pr_url, batch.id, batch.target_sha,
            ),
        )?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(true)
    }

    /// Fail a supervising batch when its supervisor died and the PR is no
    /// longer open. A closed PR cannot accept a delayed consolidated verdict,
    /// so leaving the batch supervising would strand it without a live member
    /// or an attention item.
    pub fn fail_review_batch_for_closed_pr(&self, execution_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(member) = member_for_execution_in(&tx, execution_id)? else {
            tx.commit()?;
            return Ok(false);
        };
        if member.role != ReviewBatchMemberRole::Supervisor {
            tx.commit()?;
            return Ok(false);
        }
        let Some(batch) = review_batch_by_id_in(&tx, &member.batch_id)? else {
            tx.commit()?;
            return Ok(false);
        };
        if batch.status != ReviewBatchStatus::Supervising {
            tx.commit()?;
            return Ok(false);
        }
        let now = now_string();
        tx.execute(
            "UPDATE pr_review_batch_members SET status = 'failed', terminal_at = ?1, updated_at = ?1
             WHERE id = ?2 AND status IN ('pending', 'running')",
            params![now, member.id],
        )?;
        let mut pending = PendingEvents::new();
        fail_review_batch_with_attention(
            &mut pending,
            &tx,
            &batch,
            &now,
            "Automated reviewer: PR closed before supervisor could consolidate",
            format!(
                "The consolidating supervisor for {} (batch `{}`) died before producing a \
                 verdict, and the PR is no longer open. The batch has been failed rather \
                 than retried because a delayed consolidated verdict cannot be applied.",
                batch.pr_url, batch.id,
            ),
        )?;
        commit_and_publish(tx, pending, &self.event_bus)?;
        Ok(true)
    }

    /// Fail non-terminal review batches that can never settle, so they stop
    /// occupying global reservation units.
    ///
    /// A batch is reaped when its cycle root is deleted, or when its cycle
    /// root is already terminal (`done`/`archived`) **and the batch is not a
    /// `post_merge` batch** — a post-merge batch's root is `done` by
    /// construction (the merge poller creates the batch in the same pass
    /// that marks the root merged), so that disjunct would reap every
    /// post-merge batch on the sweep pass immediately after it spawns. Also
    /// reaped: any batch (post-merge included) that has been
    /// `collecting`/`supervising`/`applying` past `stale_secs` with no
    /// non-terminal member execution and no retryable dead leaf (the
    /// leaf-retry sweep still owns those). Each reaped batch is marked
    /// `failed` and gets a [`PR_REVIEW_BATCH_STALE_ATTENTION_KIND`] item.
    pub fn reap_inert_review_batches(&self, stale_secs: u64) -> Result<Vec<String>> {
        let cutoff = (boss_engine_utils::epoch_time::now_epoch_secs() as u64)
            .saturating_sub(stale_secs)
            .to_string();
        let unproductive_completed = crate::review_verdicts::unproductive_completed_pr_review_sql();
        let sql = format!(
            "SELECT b.id, b.cycle_root_id, b.pr_url, t.deleted_at
             FROM pr_review_batches b
             JOIN tasks t ON t.id = b.cycle_root_id
             WHERE b.status NOT IN ('completed', 'failed')
               AND (
                 t.deleted_at IS NOT NULL
                 OR (b.phase != 'post_merge' AND t.status IN ('done', 'archived'))
                 OR (
                   b.quota_parked_reason IS NULL
                   AND CAST(b.updated_at AS INTEGER) < CAST(?1 AS INTEGER)
                   AND NOT EXISTS (
                     SELECT 1
                     FROM pr_review_batch_members m
                     JOIN work_executions we ON we.id = m.execution_id
                     WHERE m.batch_id = b.id
                       AND we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
                   )
                   AND NOT EXISTS (
                     SELECT 1
                     FROM pr_review_batch_members member
                     JOIN work_executions we ON we.id = member.execution_id
                     WHERE member.batch_id = b.id
                       AND member.role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer')
                       AND member.status IN ('pending', 'running', 'failed')
                       AND member.attempt < 2
                       AND NOT EXISTS (
                         SELECT 1 FROM pr_review_batch_members retry
                         WHERE retry.batch_id = member.batch_id
                           AND (b.single_reviewer != 0 OR retry.role = member.role)
                           AND retry.attempt = member.attempt + 1
                       )
                       AND (we.status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                            OR {unproductive_completed})
                   )
                 )
               )
             ORDER BY b.updated_at ASC, b.id ASC"
        );
        let mut conn = self.connect()?;
        let rows: Vec<(String, String, String, Option<String>)> = {
            let mut statement = conn.prepare(&sql)?;
            let mapped = statement.query_map(params![cutoff], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        self.fail_review_batch_rows(&mut conn, rows, stale_secs, false)
    }

    /// Fail the live pre-merge review batches of a chain whose PR just merged
    /// or closed. The PR ending is the reason, so unlike
    /// [`Self::reap_inert_review_batches`] this files no
    /// [`PR_REVIEW_BATCH_STALE_ATTENTION_KIND`] item (nothing is wrong that a
    /// human has to decide) and records the abandon cause
    /// `review_batch_pr_ended` on the member executions it retires. Only the
    /// batches reviewing `pr_url` are failed, so a replacement PR under the
    /// same root keeps its own review. Post-merge batches are left alone.
    /// Returns the failed batch ids.
    pub fn fail_pre_merge_review_batches_for_ended_pr(&self, chain_root_id: &str, pr_url: &str) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let root = crate::chain_helpers::chain_root(&conn, chain_root_id)?;
        let rows: Vec<(String, String, String, Option<String>)> = {
            let mut statement = conn.prepare(
                "SELECT b.id, b.cycle_root_id, b.pr_url, t.deleted_at
                 FROM pr_review_batches b
                 JOIN tasks t ON t.id = b.cycle_root_id
                 WHERE b.cycle_root_id = ?1
                   AND b.phase = 'pre_merge'
                   AND b.status NOT IN ('completed', 'failed')
                 ORDER BY b.updated_at ASC, b.id ASC",
            )?;
            let mapped = statement.query_map(params![root], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            mapped
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|(_, _, batch_pr_url, _)| crate::merge_evidence::same_binding(batch_pr_url, pr_url))
                .collect()
        };
        self.fail_review_batch_rows(&mut conn, rows, 0, true)
    }

    /// Fail each listed batch, retire its non-terminal members and release
    /// the revisions held for its head. `pr_ended` marks a batch retired
    /// because its PR merged or closed: it takes the `review_batch_pr_ended`
    /// abandon cause and files no stale-batch attention.
    fn fail_review_batch_rows(
        &self,
        conn: &mut rusqlite::Connection,
        rows: Vec<(String, String, String, Option<String>)>,
        stale_secs: u64,
        pr_ended: bool,
    ) -> Result<Vec<String>> {
        let now = now_string();
        let mut reaped = Vec::new();
        for (batch_id, cycle_root_id, pr_url, deleted_at) in rows {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut pending = PendingEvents::new();
            // Read before the write below so the release that follows knows
            // which head this batch was the review of.
            let reaped_target: Option<(String, String)> = tx
                .query_row(
                    "SELECT phase, target_sha FROM pr_review_batches WHERE id = ?1",
                    params![batch_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let changed = tx.execute(
                "UPDATE pr_review_batches
                 SET status = 'failed', completed_at = ?2, updated_at = ?2,
                     quota_parked_reason = NULL, quota_parked_until = NULL
                 WHERE id = ?1 AND status NOT IN ('completed', 'failed')",
                params![batch_id, now],
            )?;
            if changed == 0 {
                tx.commit()?;
                continue;
            }
            // Reaping is a terminal decision for the batch's head like any
            // other failure, so it releases the revisions held for that head
            // as [`fail_review_batch_with_attention`] does. Nothing else
            // releases a revision held for a reaped batch's head until a
            // replacement generation decides that head, and nothing does once
            // the generation cap allows no replacement.
            let pre_merge_reaped_target = reaped_target.as_ref().and_then(|(phase, target_sha)| {
                (phase == ReviewBatchPhase::PreMerge.as_str() && deleted_at.is_none()).then_some(target_sha.as_str())
            });
            if let Some(target_sha) = pre_merge_reaped_target {
                for released_id in
                    release_held_revision_after_terminal_batch_in_tx(&tx, &cycle_root_id, target_sha, &now)?
                {
                    crate::cascade_dependents_after_prereq_status_change(
                        &mut pending,
                        &tx,
                        &released_id,
                        "in_review",
                        &now,
                    )?;
                }
            }
            // The dead-root branch (`deleted_at IS NOT NULL`, or `status IN
            // (done, archived)` for a non-post-merge batch) bypasses the
            // staleness branch's "no non-terminal member" guard, so a batch
            // reaped this way can still have leaf reviewers actually
            // running in review-pool slots. Terminalize them in the same
            // transaction that frees
            // the batch's reservation, so the physical slots are freed at
            // the same moment — otherwise admission would let another batch
            // in while up to `PRE_MERGE_BATCH_RESERVATION_UNITS` physical
            // slots are still occupied, and the orphaned leaves would later
            // settle silently against a batch that is already `failed`.
            //
            // Collect the ids the UPDATE below is about to terminalize
            // FIRST, then stage an `ExecutionTerminal` event per row — the
            // same pattern `abandon_stranded_executions_on_closed_work_items`
            // uses (work/dispatch.rs). A raw UPDATE alone would leave a
            // still-`running` reviewer (this branch's whole point: a leaf
            // that was actually live when its cycle root died) with no
            // terminal event — nothing tears down its pane, cube lease, or
            // worker process even though the DB now says `abandoned`.
            let member_execution_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT we.id
                     FROM work_executions we
                     JOIN pr_review_batch_members m ON m.execution_id = we.id
                     WHERE m.batch_id = ?1
                       AND we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                )?;
                stmt.query_map(params![batch_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            crate::task_status_audit::abandon(
                &tx,
                if pr_ended {
                    crate::task_status_audit::abandon_cause::REVIEW_BATCH_PR_ENDED
                } else {
                    crate::task_status_audit::abandon_cause::REVIEW_BATCH_REAPED
                },
                "UPDATE work_executions
                 SET status = 'abandoned', finished_at = ?2
                 WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                   AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                params![batch_id, now],
            )?;
            tx.execute(
                "UPDATE work_runs
                 SET status = 'cancelled',
                     finished_at = COALESCE(finished_at, ?2),
                     result_summary = COALESCE(result_summary, ?3)
                 WHERE execution_id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                   AND (status = 'active' OR finished_at IS NULL)",
                params![
                    batch_id,
                    now,
                    if pr_ended {
                        "PR merged or closed before review completed"
                    } else {
                        "Review batch reaped"
                    }
                ],
            )?;
            for execution_id in &member_execution_ids {
                stage_execution_terminal(&mut pending, &tx, execution_id, &cycle_root_id)?;
            }
            tx.execute(
                "UPDATE pr_review_batch_members
                 SET status = 'failed', terminal_at = ?2, updated_at = ?2
                 WHERE batch_id = ?1 AND status IN ('pending', 'running')",
                params![batch_id, now],
            )?;
            if deleted_at.is_none() && !pr_ended {
                crate::workitems::insert_attention_item_row(
                    &tx,
                    &CreateAttentionItemInput::builder()
                        .work_item_id(&cycle_root_id)
                        .kind(PR_REVIEW_BATCH_STALE_ATTENTION_KIND)
                        .title("Automated reviewer: review batch reaped")
                        .body_markdown(format!(
                            "The review batch `{batch_id}` for {pr_url} was marked failed because its \
                             cycle root is gone or its members have not moved within {stale_secs}s \
                             with nothing left to retry. Its reservation is released so other PRs can \
                             be reviewed. If the PR is still open and no reviewer reported for this \
                             head, the deferred-admission sweep re-admits one replacement batch for \
                             the current head on its own (generation cap \
                             {MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS}); a second reap leaves the \
                             head unreviewed for a human to decide."
                        ))
                        .build(),
                )?;
            }
            if !pr_ended && let Some(target_sha) = pre_merge_reaped_target {
                let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                    &tx,
                    &mut pending,
                    &cycle_root_id,
                    "review_ended_without_verdict",
                    Some(target_sha),
                )?;
            }
            commit_and_publish(tx, pending, &self.event_bus)?;
            reaped.push(batch_id);
        }
        Ok(reaped)
    }
}
