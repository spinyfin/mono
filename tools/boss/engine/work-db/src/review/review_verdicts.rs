use crate::*;

#[path = "head_reconciliation.rs"]
mod head_reconciliation;

enum SkipRecording<'a> {
    Legacy,
    Settled(Option<&'a str>),
}

pub(crate) const HELD_BACK_FINDING_IDS_MIGRATION_ID: &str = "20261201_1800_held_back_finding_ids";

pub(crate) fn migrate_held_back_finding_ids(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "pr_review_verdicts", "held_back_finding_ids_json")? {
        conn.execute_batch(
            "ALTER TABLE pr_review_verdicts ADD COLUMN held_back_finding_ids_json TEXT NOT NULL DEFAULT '[]';",
        )?;
    }
    Ok(())
}

/// The reviewer completed and produced qualifying findings — a revision was
/// warranted per the severity gate, and (barring a later
/// `revision_creation_failed` amendment) one was created.
pub const REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS: &str = "completed_with_findings";
/// The reviewer completed with no revision warranted. Non-blocking findings
/// may still be present; consult `findings_count` before describing it as clean.
pub const REVIEW_GATE_OUTCOME_COMPLETED_CLEAN: &str = "completed_clean";
/// The auto-nudge breaker tripped before the reviewer ever produced a
/// parseable `ReviewResult`; the engine gave up re-prompting it. No findings
/// were ever computed for this pass.
pub const REVIEW_GATE_OUTCOME_GAVE_UP: &str = "gave_up";
/// The reviewer produced qualifying findings, but the duplicate-head guard
/// recognized this pass reviewed a head sha a prior completed pass already
/// covered and dropped it rather than minting a redundant revision.
pub const REVIEW_GATE_OUTCOME_DROPPED_DUPLICATE_HEAD: &str = "dropped_duplicate_head";
/// The reviewer produced qualifying findings and a revision was warranted,
/// but `create_revision` failed (parent no longer revisable — PR merged or
/// closed between review and now) — the findings were computed and then
/// discarded. Amended onto the row after the initial `completed_with_findings`
/// write via [`WorkDb::mark_review_verdict_revision_creation_failed`].
pub const REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED: &str = "revision_creation_failed";
/// A pre-merge supervisor produced a verdict for a `target_sha` that was no
/// longer the PR head by the time the verdict applied (a later push landed
/// while the batch was running). The verdict is recorded for the head it
/// reviewed, but no revision or follow-up is minted from it: findings about
/// a superseded head would send a worker chasing code that may already have
/// changed, and its push would in turn invalidate the batch reviewing the
/// current head. The current head owns remediation — its own batch reviews
/// it (created by the push that moved the head, or by the deferred-admission
/// sweep's re-admission arm if nothing else did). Non-informative: it says
/// nothing about the head the card shows, so the badge keeps "Not reviewed".
pub const REVIEW_GATE_OUTCOME_STALE_HEAD: &str = "stale_head";
/// The completion gate skipped automated review because the push was a no-op
/// (`sha_unchanged`, `empty_diff`, `trivial_diff`, or `pure_rebase`). Recorded
/// per-head on the chain root without moving `last_reviewed_sha`.
pub const REVIEW_GATE_OUTCOME_SKIPPED_NOOP: &str = "skipped_noop";
/// No authored change from a verified clean baseline. This is inherited
/// clearance, not a new reviewer pass; it does not advance the cycle counter.
pub const REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN: &str = "skipped_noop_clean";
/// The completion gate skipped automated review because the PR's review-cycle
/// counter reached `max_review_cycles`. Recorded per-head on the chain root
/// without moving `last_reviewed_sha`.
pub const REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP: &str = "skipped_cycle_cap";

/// Gate outcomes that mean the completion gate explicitly declined to run an
/// AI review for this head without moving `last_reviewed_sha`. Only
/// `skipped_noop_clean` carries verified clean clearance; the other outcomes
/// describe why a head remains unreviewed.
pub const SKIPPED_GATE_OUTCOMES: [&str; 3] = [
    REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
    REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
    REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN,
];

/// SQL list literal for [`SKIPPED_GATE_OUTCOMES`]. Engine-owned constants,
/// safe to interpolate.
pub(crate) fn skipped_gate_outcomes_sql() -> String {
    SKIPPED_GATE_OUTCOMES
        .iter()
        .map(|outcome| format!("'{outcome}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Gate outcomes that represent a real completed judgement about a pass —
/// the only ones the AI-review badge (`attach_ai_review_state`) will ever
/// render as `"reviewed_with_findings"` / `"reviewed_all_clear"`.
/// `gave_up`, `dropped_duplicate_head` and `stale_head` are deliberately
/// excluded: none is positive evidence of anything about the current head (a
/// give-up never produced a result; a dropped-duplicate pass reviewed a head
/// an EARLIER, still-informative row already covers; a stale-head pass
/// reviewed a head the PR has since moved past), so a badge resolver must
/// skip past them and keep looking rather than surface any as if it were a
/// completed verdict. The card projection additionally requires a match to
/// the current PR head.
pub const INFORMATIVE_GATE_OUTCOMES: [&str; 3] = [
    REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
    REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED,
];

/// Whether `gate_outcome` is one of [`INFORMATIVE_GATE_OUTCOMES`] — the
/// same "does this outcome represent a real completed judgement" test the
/// AI-review badge resolver applies, exposed so callers outside this module
/// (currently `bossctl review show`) can classify a verdict row without
/// re-deriving the list themselves.
pub fn is_informative_gate_outcome(gate_outcome: &str) -> bool {
    INFORMATIVE_GATE_OUTCOMES.contains(&gate_outcome)
}

/// Gate outcomes that mean the pass produced a `ReviewResult`. This is
/// [`INFORMATIVE_GATE_OUTCOMES`] plus `dropped_duplicate_head` and
/// `stale_head`: those passes did produce a result, then the engine
/// declined to act on it — the duplicate-head guard because an earlier
/// informative row already covers the same head, the stale-head guard
/// because the PR head had moved past the reviewed one. Badge lookup still
/// skips both (it must look through to a pass covering the current head);
/// stalled-reviewer "was a result written?" must not, or a missed Stop hook
/// after such a finalize would re-fire the review instead of advancing the
/// card.
pub const REVIEW_RESULT_GATE_OUTCOMES: [&str; 5] = [
    REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
    REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED,
    REVIEW_GATE_OUTCOME_DROPPED_DUPLICATE_HEAD,
    REVIEW_GATE_OUTCOME_STALE_HEAD,
];

/// SQL list literal for [`REVIEW_RESULT_GATE_OUTCOMES`]. Engine-owned
/// constants, safe to interpolate.
pub(crate) fn review_result_gate_outcomes_sql() -> String {
    REVIEW_RESULT_GATE_OUTCOMES
        .iter()
        .map(|outcome| format!("'{outcome}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `metadata.key` stamped once, the first time this engine knows about
/// `pr_review_verdicts`. Completed `pr_review` rows created before this
/// unix-seconds value cannot be classified as "completed without a verdict":
/// the table did not exist to receive one. See
/// [`unproductive_completed_pr_review_sql`].
pub const PR_REVIEW_VERDICTS_SINCE_METADATA_KEY: &str = "pr_review_verdicts_since";

/// SQL boolean over a `work_executions` row aliased `we`: a completed
/// `pr_review` that did not produce a durable judgement.
///
/// That is a `gave_up` verdict, or a missing verdict on a pass created at
/// or after [`PR_REVIEW_VERDICTS_SINCE_METADATA_KEY`]. `dropped_duplicate_head`
/// is excluded: finalize already advanced that card to `in_review` because
/// an earlier informative pass covers the head. Treating it as dead would
/// yank the card back to Doing, re-review the same SHA, drop as a
/// duplicate again, and loop until the churn guard parks it.
pub(crate) fn unproductive_completed_pr_review_sql() -> String {
    unproductive_completed_pr_review_sql_for("we")
}

/// Parameterized alias form of [`unproductive_completed_pr_review_sql`].
pub(crate) fn unproductive_completed_pr_review_sql_for(alias: &str) -> String {
    format!(
        "({alias}.status = 'completed' AND (
            EXISTS (
                SELECT 1 FROM pr_review_verdicts rv
                WHERE rv.execution_id = {alias}.id
                  AND rv.gate_outcome = '{gave_up}'
            )
            OR (
                NOT EXISTS (
                    SELECT 1 FROM pr_review_verdicts rv
                    WHERE rv.execution_id = {alias}.id
                )
                AND CAST({alias}.created_at AS INTEGER) >= COALESCE(
                    (SELECT CAST(value AS INTEGER) FROM metadata WHERE key = '{since_key}'),
                    0
                )
            )
        ))",
        gave_up = REVIEW_GATE_OUTCOME_GAVE_UP,
        since_key = PR_REVIEW_VERDICTS_SINCE_METADATA_KEY,
    )
}

/// SQL boolean over a `work_executions` row aliased `alias`: a `pr_review`
/// attempt that did not yield a durable judgement — a dead terminal status or a
/// completed give-up ([`unproductive_completed_pr_review_sql_for`]). The one
/// definition of "dead review attempt" shared by the recovery sweep's candidate
/// list, its churn count and the board's review-readiness projection.
pub(crate) fn dead_pr_review_attempt_sql(alias: &str) -> String {
    format!(
        "({alias}.status IN ('orphaned', 'abandoned', 'failed', 'cancelled') OR {})",
        unproductive_completed_pr_review_sql_for(alias)
    )
}

/// SQL boolean over `work_executions` row `alias`: no later `pr_review`
/// attempt of the same work item exists, so `alias` is the item's newest
/// review. `later` is a free alias for the inner row.
pub(crate) fn latest_pr_review_attempt_sql(alias: &str, later: &str) -> String {
    format!(
        "NOT EXISTS (
            SELECT 1 FROM work_executions {later}
            WHERE {later}.work_item_id = {alias}.work_item_id
              AND {later}.kind = 'pr_review'
              AND ({later}.created_at > {alias}.created_at
                   OR ({later}.created_at = {alias}.created_at AND {later}.id > {alias}.id))
        )"
    )
}

/// SQL boolean over a `tasks` row (`task`) and its `work_executions` row
/// (`exec`, with `later` as a free alias for the inner latest-attempt check):
/// the task and execution form a dead `pr_review` recovery candidate. Shared by
/// [`WorkDb::list_dead_pr_review_candidates`] and the board's `review_due`
/// projection so both agree on eligibility, PR URL requirement, dead status,
/// and latest-attempt selection.
pub(crate) fn dead_pr_review_candidate_where_sql(task: &str, exec: &str, later: &str) -> String {
    let eligible = dead_review_recovery_eligible_sql(task);
    let dead = dead_pr_review_attempt_sql(exec);
    let latest = latest_pr_review_attempt_sql(exec, later);
    format!(
        "({eligible}
          AND NULLIF({task}.pr_url, '') IS NOT NULL
          AND {exec}.kind = 'pr_review'
          AND {dead}
          AND {latest})"
    )
}

/// SQL boolean over a `tasks` row aliased `task`: the review recovery sweep may
/// act on it — live, not done/archived, not parked, not held by a positioning
/// refusal, and not routed through batch admission by a deferred marker.
pub(crate) fn dead_review_recovery_eligible_sql(task: &str) -> String {
    let upkeep = crate::parking::upkeep_eligible_task_sql(task);
    let not_held = crate::dispatch_helpers::not_positioning_held_sql(task);
    format!(
        "({task}.deleted_at IS NULL
          AND {task}.status NOT IN ('done', 'archived')
          AND {upkeep}
          AND {not_held}
          AND NOT EXISTS (
              SELECT 1 FROM work_attention_items ai
              WHERE ai.work_item_id = {task}.id
                AND ai.kind = 'pr_review_admission_deferred'
                AND ai.status = 'open'
          ))"
    )
}

/// What `boss_engine::completion::WorkerCompletionHandler::finalize_pr_review_pass`
/// knows about a completed reviewer pass at the moment it calls
/// [`WorkDb::record_worker_pr_completion`]. Written into `pr_review_verdicts`
/// in the SAME transaction as that call so a `pr_review` pass can never reach
/// `completed` without a durable verdict row, and a verdict row can never
/// exist for a pass that didn't actually complete.
///
/// `revision_task_id` is deliberately absent here — whether a revision is
/// actually created is decided by a separate `create_revision` call the
/// completion transaction cannot include (it requires the parent to already
/// have transitioned to `in_review`, which this same completion write is
/// what performs). Recorded afterward via
/// [`WorkDb::set_review_verdict_revision_task_id`] on success, or
/// [`WorkDb::mark_review_verdict_revision_creation_failed`] on failure — see
/// those methods' docs for why an amend-after-the-fact still satisfies "a
/// verdict cannot exist without its pass": the row itself is born in the
/// same transaction as the pass; only its `revision_task_id` /
/// `gate_outcome` fields the amend.
#[derive(Debug, Clone)]
pub struct ReviewVerdictInput {
    pub head_sha: Option<String>,
    pub findings_count: i64,
    /// The severity gate's own answer for this pass — did the findings
    /// warrant a revision — independent of what happened to that answer
    /// afterward. It stays `true` for both destroy paths
    /// (`dropped_duplicate_head`, `revision_creation_failed`): the gate did
    /// warrant a revision in both cases, even though none exists. Whether a
    /// revision was actually minted, suppressed as a duplicate, or lost to a
    /// failed `create_revision` is entirely encoded in `gate_outcome`; do not
    /// derive that from this field.
    pub revision_warranted: bool,
    pub gate_outcome: &'static str,
}

/// A durable per-pass review verdict row, as recorded in `pr_review_verdicts`.
/// See [`ReviewVerdictInput`] and [`WorkDb::latest_review_verdict`].
///
/// Constructed via [`map_review_verdict`]'s DB-mapper struct literal, not the
/// derived builder below — the builder exists for the (currently absent, but
/// project-convention-mandated at >5 fields) construction sites outside the
/// mapper, mirroring `Task`/`WorkExecution`.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewVerdict {
    pub id: String,
    pub execution_id: String,
    pub work_item_id: String,
    pub head_sha: Option<String>,
    pub findings_count: i64,
    /// The severity gate's own answer, independent of `gate_outcome` — see
    /// [`ReviewVerdictInput::revision_warranted`] for why it does not track
    /// whether a revision actually exists.
    pub revision_warranted: bool,
    pub gate_outcome: String,
    pub revision_task_id: Option<String>,
    pub created_at: String,
    /// Finding ids withheld from remediation because a prior rejection still stands.
    #[builder(default)]
    pub held_back_finding_ids: Vec<String>,
}

/// Pinned review verdict, optional batch endpoints, and optional supervisor
/// proposal payload associated with a review-finding revision task.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RevisionReviewVerdictRecord {
    pub verdict: ReviewVerdict,
    pub batch_id: Option<String>,
    pub batch_base_sha: Option<String>,
    pub batch_target_sha: Option<String>,
    pub proposal_id: Option<String>,
    pub proposal_payload_json: Option<String>,
}

fn map_review_verdict(row: &rusqlite::Row) -> rusqlite::Result<ReviewVerdict> {
    Ok(ReviewVerdict {
        id: row.get(0)?,
        execution_id: row.get(1)?,
        work_item_id: row.get(2)?,
        head_sha: row.get(3)?,
        findings_count: row.get(4)?,
        revision_warranted: row.get::<_, i64>(5)? != 0,
        gate_outcome: row.get(6)?,
        revision_task_id: row.get(7)?,
        created_at: row.get(8)?,
        held_back_finding_ids: serde_json::from_str(&row.get::<_, String>(9)?)
            .map_err(|err| rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(err)))?,
    })
}

/// The most recently recorded review verdict for `work_item_id`, or `None`
/// if no `pr_review` pass has ever completed for it. Shared by
/// [`WorkDb::latest_review_verdict`] and
/// [`WorkDb::already_reviewed_at_head_in_tx`] so both read the same query
/// against either a fresh connection or an already-open transaction.
///
/// Skip outcomes ([`SKIPPED_GATE_OUTCOMES`]) record why no review will run at a
/// head; they are not review results. They are excluded so a skip never
/// displaces the real verdict as "latest" (which would, for example, make an
/// already-reviewed head look unreviewed).
fn latest_review_verdict_in(conn: &rusqlite::Connection, work_item_id: &str) -> Result<Option<ReviewVerdict>> {
    let placeholders = (0..SKIPPED_GATE_OUTCOMES.len())
        .map(|i| format!("?{}", i + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT id, execution_id, work_item_id, head_sha, findings_count,
                revision_warranted, gate_outcome, revision_task_id, created_at, held_back_finding_ids_json
         FROM pr_review_verdicts
         WHERE work_item_id = ?1
           AND gate_outcome NOT IN ({placeholders})
         ORDER BY created_at DESC, id DESC
         LIMIT 1"
    );
    let params = std::iter::once(work_item_id).chain(SKIPPED_GATE_OUTCOMES.iter().copied());
    conn.query_row(&sql, rusqlite::params_from_iter(params), map_review_verdict)
        .optional()
        .map_err(Into::into)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Insert the durable per-pass review verdict row for `execution_id`,
    /// against an already-open transaction. Called from
    /// [`Self::record_worker_pr_completion`] so a `pr_review` pass can never
    /// reach `completed` without a verdict row committing atomically with it.
    pub fn insert_review_verdict_in_tx(
        conn: &Connection,
        execution_id: &str,
        work_item_id: &str,
        input: &ReviewVerdictInput,
    ) -> Result<()> {
        let id = next_id("rvv");
        let now = now_string();
        conn.execute(
            "INSERT INTO pr_review_verdicts (
                id, execution_id, work_item_id, head_sha, findings_count,
                revision_warranted, gate_outcome, revision_task_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![
                id,
                execution_id,
                work_item_id,
                input.head_sha,
                input.findings_count,
                input.revision_warranted as i64,
                input.gate_outcome,
                now,
            ],
        )?;
        Ok(())
    }

    /// Insert the durable per-batch review verdict row for a supervisor
    /// proposal. `batch_id` / `proposal_id` uniqueness makes reapply a no-op
    /// even when the origin PR changed state between attempts.
    pub(crate) fn insert_batch_review_verdict_in_tx(
        conn: &Connection,
        execution_id: &str,
        work_item_id: &str,
        batch_id: &str,
        proposal_id: &str,
        input: &ReviewVerdictInput,
        revision_task_id: Option<&str>,
    ) -> Result<String> {
        let id = next_id("rvv");
        let now = now_string();
        conn.execute(
            "INSERT INTO pr_review_verdicts (
                id, execution_id, work_item_id, head_sha, findings_count,
                revision_warranted, gate_outcome, revision_task_id, created_at,
                batch_id, proposal_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                id,
                execution_id,
                work_item_id,
                input.head_sha,
                input.findings_count,
                input.revision_warranted as i64,
                input.gate_outcome,
                revision_task_id,
                now,
                batch_id,
                proposal_id,
            ],
        )?;
        Ok(id)
    }

    /// Record a per-head skip verdict (`skipped_noop` or `skipped_cycle_cap`)
    /// on `cycle_root_id` without modifying `last_reviewed_sha` or
    /// `review_cycle`. Falls back to `cycle_root_id`'s stored `pr_head_sha`
    /// when the caller had no `head_sha`, and is idempotent per
    /// `(execution_id, work_item_id, head_sha, gate_outcome)`.
    pub fn record_skip_review_verdict(
        &self,
        execution_id: &str,
        cycle_root_id: &str,
        head_sha: Option<&str>,
        gate_outcome: &'static str,
    ) -> Result<()> {
        self.record_review_skip(
            execution_id,
            cycle_root_id,
            head_sha,
            gate_outcome,
            SkipRecording::Legacy,
            None,
        )
    }

    /// Record the size gate's evidence even when skip settlement is disabled.
    pub fn record_skip_review_verdict_with_reason(
        &self,
        execution_id: &str,
        cycle_root_id: &str,
        head_sha: Option<&str>,
        gate_outcome: &'static str,
        skip_reason: &str,
    ) -> Result<()> {
        self.record_review_skip(
            execution_id,
            cycle_root_id,
            head_sha,
            gate_outcome,
            SkipRecording::Legacy,
            Some(skip_reason),
        )
    }

    /// Settle a completion's skip and its superseded admission request in one
    /// transaction. Callers may supply a baseline only after verifying that
    /// the authored diff is unchanged; its clean verdict is checked here.
    /// Size-gate evidence is saved in the same transaction, independently of
    /// standing merge requests and their approval gates.
    pub fn record_settled_review_skip(
        &self,
        execution_id: &str,
        cycle_root_id: &str,
        head_sha: Option<&str>,
        gate_outcome: &'static str,
        clean_baseline: Option<&str>,
        skip_reason: Option<&str>,
    ) -> Result<()> {
        self.record_review_skip(
            execution_id,
            cycle_root_id,
            head_sha,
            gate_outcome,
            SkipRecording::Settled(clean_baseline),
            skip_reason,
        )
    }

    /// Size-gate evidence for a skipped head, absent for verdicts from older engines.
    pub fn review_skip_reason(&self, work_item_id: &str, head: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        crate::review_skip_policy::reason_at_head(&conn, work_item_id, head)
    }

    fn record_review_skip(
        &self,
        execution_id: &str,
        cycle_root_id: &str,
        head_sha: Option<&str>,
        gate_outcome: &'static str,
        recording: SkipRecording<'_>,
        skip_reason: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut gate_outcome = gate_outcome;
        if gate_outcome == REVIEW_GATE_OUTCOME_SKIPPED_NOOP
            && let SkipRecording::Settled(Some(baseline)) = recording
            && matches!(
                crate::review_badge::gate_outcome_at_head(&tx, cycle_root_id, baseline)?.as_deref(),
                Some(REVIEW_GATE_OUTCOME_COMPLETED_CLEAN | REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN)
            )
        {
            gate_outcome = REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN;
        }
        let resolved_head: Option<String> = match head_sha.filter(|sha| !sha.is_empty()) {
            Some(sha) => Some(sha.to_owned()),
            None => tx
                .query_row(
                    "SELECT NULLIF(pr_head_sha, '') FROM tasks WHERE id = ?1",
                    params![cycle_root_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten(),
        };
        let exists: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM pr_review_verdicts
                WHERE execution_id = ?1
                  AND work_item_id = ?2
                  AND gate_outcome = ?3
                  AND COALESCE(head_sha, '') = COALESCE(?4, '')
            )",
            params![execution_id, cycle_root_id, gate_outcome, resolved_head],
            |row| row.get(0),
        )?;
        if !exists {
            Self::insert_review_verdict_in_tx(
                &tx,
                execution_id,
                cycle_root_id,
                &ReviewVerdictInput {
                    head_sha: resolved_head.clone(),
                    findings_count: 0,
                    revision_warranted: false,
                    gate_outcome,
                },
            )?;
        }
        if let Some(reason) = skip_reason {
            let reason: ReviewSkipReason = reason.parse()?;
            tx.execute(
                "UPDATE pr_review_verdicts SET skip_reason = ?5
                 WHERE execution_id = ?1 AND work_item_id = ?2 AND gate_outcome = ?3
                   AND COALESCE(head_sha, '') = COALESCE(?4, '')",
                params![
                    execution_id,
                    cycle_root_id,
                    gate_outcome,
                    resolved_head,
                    reason.as_str()
                ],
            )?;
        }
        if matches!(recording, SkipRecording::Settled(_))
            && let Some(head) = resolved_head.as_deref()
        {
            crate::review_batches::resolve_admission_deferred_attention_for_cycle_in_tx(&tx, cycle_root_id, head)?;
        }
        let mut pending = PendingEvents::new();
        let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
            &tx,
            &mut pending,
            cycle_root_id,
            "review_skipped",
            resolved_head.as_deref(),
        )?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Record that the revision a verdict predicted (`gate_outcome =
    /// completed_with_findings`) was actually created. Best-effort follow-up
    /// write, outside the completion transaction — `create_revision` cannot
    /// run inside it (see `finalize_pr_review_pass`: the create-time
    /// revisability gate is evaluated after the parent has already
    /// transitioned to `in_review`, which is what that transaction does).
    /// A failure here is logged and swallowed by the caller; it never
    /// invalidates the revision that was actually created.
    pub fn set_review_verdict_revision_task_id(&self, execution_id: &str, revision_task_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let rows = conn.execute(
            "UPDATE pr_review_verdicts SET revision_task_id = ?2 WHERE execution_id = ?1",
            params![execution_id, revision_task_id],
        )?;
        if rows == 0 {
            tracing::warn!(execution_id, revision_task_id, "review verdict amend matched no row");
        }
        Ok(())
    }

    /// Amend a verdict from `completed_with_findings` to
    /// `revision_creation_failed` when `create_revision` fails after the
    /// verdict was written — the destroy path this whole mechanism exists to
    /// catch (findings computed, then silently discarded because the parent
    /// was no longer revisable). Without this the row would keep claiming
    /// `completed_with_findings` with no revision to show for it, which reads
    /// identically to a revision that simply hasn't dispatched yet.
    pub fn mark_review_verdict_revision_creation_failed(&self, execution_id: &str) -> Result<()> {
        let conn = self.connect()?;
        let rows = conn.execute(
            "UPDATE pr_review_verdicts SET gate_outcome = ?2 WHERE execution_id = ?1",
            params![execution_id, REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED],
        )?;
        if rows == 0 {
            tracing::warn!(execution_id, "review verdict amend matched no row");
        }
        Ok(())
    }

    /// The most recently recorded review verdict for `work_item_id`, or
    /// `None` if no `pr_review` pass has ever completed for it (pre-migration
    /// history, or genuinely never reviewed). Callers must treat `None` as
    /// "unknown" — never infer a clean verdict from its absence.
    pub fn latest_review_verdict(&self, work_item_id: &str) -> Result<Option<ReviewVerdict>> {
        let conn = self.connect()?;
        latest_review_verdict_in(&conn, work_item_id)
    }

    /// True when `target_sha` already has a durable, informative `pr_review`
    /// verdict recorded against `work_item_id` — read inside `tx` so callers
    /// that must answer this question before deciding whether to admit a new
    /// batch (e.g. [`Self::create_pre_merge_review_batch_for_pool`]) see a
    /// consistent snapshot with the rest of that transaction.
    pub fn already_reviewed_at_head_in_tx(
        tx: &rusqlite::Connection,
        work_item_id: &str,
        target_sha: &str,
    ) -> Result<bool> {
        Ok(latest_review_verdict_in(tx, work_item_id)?.is_some_and(|verdict| {
            is_informative_gate_outcome(&verdict.gate_outcome) && verdict.head_sha.as_deref() == Some(target_sha)
        }))
    }

    /// True when completion already recorded a skip for `target_sha` on
    /// `work_item_id`. Automatic admission must not mint another batch for a
    /// head the PR settled as skipped; an explicit start still may.
    pub fn skip_recorded_at_head_in_tx(
        tx: &rusqlite::Connection,
        work_item_id: &str,
        target_sha: &str,
    ) -> Result<bool> {
        let sql = format!(
            "SELECT EXISTS(
                SELECT 1 FROM pr_review_verdicts
                WHERE work_item_id = ?1
                  AND head_sha = ?2
                  AND gate_outcome IN ({skips})
            )",
            skips = skipped_gate_outcomes_sql(),
        );
        tx.query_row(&sql, params![work_item_id, target_sha], |row| row.get(0))
            .map_err(Into::into)
    }

    /// True when completion already recorded a no-op skip (`skipped_noop` or
    /// `skipped_noop_clean`, excluding `skipped_cycle_cap`) for `target_sha` on
    /// `work_item_id`. Used when an active merge request authorises reviewing a
    /// head that previously hit the review-cycle cap while still honouring
    /// verified no-op skips.
    pub fn noop_skip_recorded_at_head_in_tx(
        tx: &rusqlite::Connection,
        work_item_id: &str,
        target_sha: &str,
    ) -> Result<bool> {
        let sql = format!(
            "SELECT EXISTS(
                SELECT 1 FROM pr_review_verdicts
                WHERE work_item_id = ?1
                  AND head_sha = ?2
                  AND gate_outcome IN ('{noop}', '{noop_clean}')
            )",
            noop = REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            noop_clean = REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN,
        );
        tx.query_row(&sql, params![work_item_id, target_sha], |row| row.get(0))
            .map_err(Into::into)
    }

    /// The review verdict recorded for a specific execution, if any. Used by
    /// tests and by the two amend paths' callers to confirm the row they
    /// expect exists before/after an amend.
    pub fn review_verdict_for_execution(&self, execution_id: &str) -> Result<Option<ReviewVerdict>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT id, execution_id, work_item_id, head_sha, findings_count,
                    revision_warranted, gate_outcome, revision_task_id, created_at, held_back_finding_ids_json
             FROM pr_review_verdicts
             WHERE execution_id = ?1",
            params![execution_id],
            map_review_verdict,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Every review verdict recorded for `work_item_id`, most recent first —
    /// the full attempt history, including non-informative outcomes
    /// (`gave_up`, `dropped_duplicate_head`). Backs `bossctl review show`'s
    /// both the "latest informative verdict" view (callers filter with
    /// [`is_informative_gate_outcome`] to find it) and the "repeated
    /// attempts" history view.
    pub fn review_verdicts_for_work_item(&self, work_item_id: &str) -> Result<Vec<ReviewVerdict>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, execution_id, work_item_id, head_sha, findings_count,
                    revision_warranted, gate_outcome, revision_task_id, created_at, held_back_finding_ids_json
             FROM pr_review_verdicts
             WHERE work_item_id = ?1
             ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![work_item_id], map_review_verdict)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Load the immediately preceding informative pre-merge review round for
    /// `cycle_root_id`'s `pr_url` (excluding `exclude_batch_id`, if any), to
    /// seed a repeat delta re-review brief with the prior round's findings.
    ///
    /// Reads structured findings from `worker_proposals.payload_json` when the
    /// prior round was a review batch (either a two-leaf + supervisor batch or
    /// a prior single-reviewer delta batch). Falls back to the minted revision
    /// task's rendered instructions when the prior round came from the legacy
    /// single-reviewer path. Returns `None` when no informative pre-merge
    /// verdict exists for this PR.
    pub fn latest_prior_pre_merge_review_round(
        &self,
        cycle_root_id: &str,
        pr_url: &str,
        exclude_batch_id: Option<&str>,
    ) -> Result<Option<boss_pr_review::PriorReviewRound>> {
        let conn = self.connect()?;
        let root = crate::chain_helpers::chain_root(&conn, cycle_root_id)?;
        let mut family_ids = crate::chain_helpers::collect_chain_revision_ids_including_deleted(&conn, &root)?;
        family_ids.push(root);
        let id_placeholders = vec!["?"; family_ids.len()].join(", ");
        let informative_outcomes = INFORMATIVE_GATE_OUTCOMES
            .iter()
            .map(|outcome| format!("'{outcome}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT v.head_sha, p.payload_json, t.description
             FROM pr_review_verdicts v
             LEFT JOIN worker_proposals p ON p.id = v.proposal_id
             LEFT JOIN pr_review_batches b ON b.id = v.batch_id
             LEFT JOIN work_executions e ON e.id = v.execution_id
             LEFT JOIN tasks t ON t.id = v.revision_task_id
             WHERE v.work_item_id IN ({id_placeholders})
               AND v.gate_outcome IN ({informative_outcomes})
               AND COALESCE(b.phase, 'pre_merge') = 'pre_merge'
               AND COALESCE(b.pr_url, e.pr_url) = ?
               AND (? IS NULL OR v.batch_id IS NULL OR v.batch_id != ?)
             ORDER BY v.created_at DESC, v.id DESC
             LIMIT 1"
        );
        let mut values: Vec<&dyn rusqlite::ToSql> = family_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        values.push(&pr_url);
        values.push(&exclude_batch_id);
        values.push(&exclude_batch_id);
        let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
            .query_row(&sql, values.as_slice(), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        let Some((head_sha, payload_json, revision_description)) = row else {
            return Ok(None);
        };
        if let Some(payload_json) = payload_json {
            let payload: boss_protocol::ReviewVerdictProposalPayload =
                serde_json::from_str(&payload_json).context("parsing prior review_verdict proposal payload")?;
            let verdict: boss_pr_review::SupervisorVerdict =
                serde_json::from_value(payload.verdict).context("parsing prior SupervisorVerdict for delta brief")?;
            let held_for_scope = verdict.findings.iter().any(|finding| finding.scope_expanding);
            // The prior summary narrates every finding, including the ones
            // held for a scope decision, and would prime the reviewer to
            // re-raise them without the scope flag; drop it when any were
            // filtered below.
            let summary = (!held_for_scope).then_some(verdict.summary);
            let findings = verdict
                .findings
                .into_iter()
                // Scope-expanding findings are routed to a human decision (or
                // already queued/dropped); carrying them into the delta brief
                // would make the reviewer re-emit them as ordinary must-fix.
                .filter(|finding| !finding.scope_expanding)
                .map(|finding| {
                    let detail = finding.detail_with_required_changes();
                    boss_pr_review::PriorReviewFinding::builder()
                        .maybe_id(finding.id)
                        .severity(finding.severity)
                        .category(finding.category)
                        .file(finding.file)
                        .maybe_location(finding.location)
                        .title(finding.title)
                        .detail(detail)
                        .build()
                })
                .collect();
            let resolved_head = if !verdict.target_sha.is_empty() {
                Some(verdict.target_sha)
            } else {
                head_sha
            };
            return Ok(Some(
                boss_pr_review::PriorReviewRound::builder()
                    .maybe_head_sha(resolved_head)
                    .maybe_summary(summary)
                    .findings(findings)
                    .build(),
            ));
        }
        let legacy_instructions = revision_description
            .map(|desc| desc.trim().to_owned())
            .filter(|desc| !desc.is_empty());
        Ok(Some(
            boss_pr_review::PriorReviewRound::builder()
                .maybe_head_sha(head_sha)
                .maybe_legacy_revision_instructions(legacy_instructions)
                .build(),
        ))
    }

    /// Resolve the pre-merge review verdict that spawned `revision_task_id`
    /// (or its `created_via` provenance token when `revision_task_id` points
    /// at the ordinary sibling revision, as in `pr_review:scope-accepted:`).
    pub fn review_verdict_for_revision_task(
        &self,
        revision_task_id: &str,
        created_via: &str,
    ) -> Result<Option<RevisionReviewVerdictRecord>> {
        fn map_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RevisionReviewVerdictRecord> {
            Ok(RevisionReviewVerdictRecord {
                verdict: map_review_verdict(row)?,
                batch_id: row.get(10)?,
                batch_base_sha: row.get(11)?,
                batch_target_sha: row.get(12)?,
                proposal_id: row.get(13)?,
                proposal_payload_json: row.get(14)?,
            })
        }

        const SELECT_PREFIX: &str = "
            SELECT v.id, v.execution_id, v.work_item_id, v.head_sha, v.findings_count,
                   v.revision_warranted, v.gate_outcome, v.revision_task_id, v.created_at,
                   v.held_back_finding_ids_json,
                   v.batch_id, b.base_sha, b.target_sha, v.proposal_id, p.payload_json
            FROM pr_review_verdicts v
            LEFT JOIN pr_review_batches b ON b.id = v.batch_id
            LEFT JOIN worker_proposals p ON p.id = v.proposal_id";

        let conn = self.connect()?;
        if let Some(record) = conn
            .query_row(
                &format!(
                    "{SELECT_PREFIX}
                     WHERE v.revision_task_id = ?1
                       AND COALESCE(b.phase, 'pre_merge') = 'pre_merge'
                     ORDER BY v.created_at DESC, v.id DESC
                     LIMIT 1"
                ),
                params![revision_task_id],
                map_record,
            )
            .optional()?
        {
            return Ok(Some(record));
        }

        // Non-blocking routing creates multiple destinations from one verdict
        // and records their membership in pr_review_finding_routes rather than
        // pr_review_verdicts.revision_task_id. Resolve those before falling
        // back to the ordinary created_via proposal/execution id.
        if crate::schema_init::table_exists(&conn, "pr_review_finding_routes")?
            && let Some(record) = conn
                .query_row(
                    &format!(
                        "{SELECT_PREFIX}
                         WHERE EXISTS (
                             SELECT 1 FROM pr_review_finding_routes r
                             WHERE r.verdict_id = v.id
                               AND r.destination_task_id = ?1
                         )
                           AND COALESCE(b.phase, 'pre_merge') = 'pre_merge'
                         ORDER BY v.created_at DESC, v.id DESC
                         LIMIT 1"
                    ),
                    params![revision_task_id],
                    map_record,
                )
                .optional()?
        {
            return Ok(Some(record));
        }

        let origin_token = created_via
            .strip_prefix(crate::review_scope_gate::CREATED_VIA_ACCEPTED_PREFIX)
            .or_else(|| created_via.strip_prefix(crate::review_findings_followup::CREATED_VIA_OUT_OF_DIFF_PREFIX))
            .or_else(|| {
                if created_via.starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX)
                    || created_via.starts_with(crate::review_scope_gate::CREATED_VIA_PREFIX)
                    || created_via.starts_with(crate::review_scope_gate::CREATED_VIA_FOLLOWUP_PREFIX)
                {
                    None
                } else {
                    created_via.strip_prefix(boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX)
                }
            })
            .map(str::trim)
            .filter(|token| !token.is_empty());

        let Some(token) = origin_token else {
            return Ok(None);
        };
        conn.query_row(
            &format!(
                "{SELECT_PREFIX}
                 WHERE (v.proposal_id = ?1 OR v.execution_id = ?1)
                   AND COALESCE(b.phase, 'pre_merge') = 'pre_merge'
                 ORDER BY v.created_at DESC, v.id DESC
                 LIMIT 1"
            ),
            params![token],
            map_record,
        )
        .optional()
        .map_err(Into::into)
    }
}
