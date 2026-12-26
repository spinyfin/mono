//! Durable state for draft pull requests the engine owns and will publish.
//!
//! Rows are keyed by PR URL, so later fixing runs on the same PR find the
//! ownership recorded when it was created. Every gate that depends on stored
//! state is re-evaluated inside the transaction that claims an attempt.
use super::draft_publication_watch::producer_hold;
use super::pr_draft_state;
use super::*;

pub use boss_engine_storage_values::draft_publication::{
    DRAFT_CREATED_PROPERTY, DRAFT_PUBLISHED_PROPERTY, DRAFT_RETURNED_PROPERTY, MARKED_READY_BASIS, OBSERVED_BASIS,
};

pub(crate) const MIGRATION_ID: &str = "20261223_1238_pr_draft_publications";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_draft_publications (
            pr_url TEXT PRIMARY KEY NOT NULL,
            work_item_id TEXT NOT NULL,
            manual INTEGER NOT NULL DEFAULT 0,
            delivered_head TEXT,
            delivered_execution_id TEXT,
            delivered_at TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            claim_token INTEGER NOT NULL DEFAULT 0,
            next_attempt_at INTEGER,
            stopped INTEGER NOT NULL DEFAULT 0,
            published_head TEXT,
            published_at TEXT,
            reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// One engine-owned draft PR.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct DraftPublication {
    pub pr_url: String,
    pub work_item_id: String,
    /// A person asked to publish this PR themselves.
    pub manual: bool,
    /// The exact head whose delivery the engine accepted.
    pub delivered_head: Option<String>,
    pub delivered_execution_id: Option<String>,
    pub delivered_at: Option<String>,
    /// Attempts made for the current delivered head.
    pub attempts: u32,
    /// Epoch seconds before which no further attempt may start.
    pub next_attempt_at: Option<i64>,
    /// No further attempt is made until a new head is delivered.
    pub stopped: bool,
    pub published_head: Option<String>,
    pub published_at: Option<String>,
    /// Plain-language reason the PR is still waiting, retrying or stopped.
    pub reason: Option<String>,
}

/// Why stored state does not allow an attempt to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftBlocker {
    NotOwned,
    AlreadyPublished,
    Manual,
    NotDelivered,
    StaleHead,
    /// A newer head has been observed since this observation was requested.
    StaleObservation,
    ProducerActive,
    /// A run newer than the delivering one stopped without delivering.
    Superseded,
    Stopped,
    BackingOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftClaim {
    /// This caller holds attempt number `attempt` until the lease expires.
    /// `token` is never reused, unlike `attempt`.
    Claimed {
        attempt: u32,
        token: i64,
    },
    Blocked(DraftBlocker),
}

/// What a failed attempt leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftAttemptFailure {
    /// No request was sent, so the attempt is handed back.
    NotSent,
    /// No request was sent, but asking again before this time is pointless.
    Defer(i64),
    RetryAt(i64),
    Stop,
}

pub(super) fn load(conn: &Connection, pr_url: &str) -> Result<Option<DraftPublication>> {
    Ok(conn
        .query_row(
            "SELECT pr_url, work_item_id, manual, delivered_head, delivered_execution_id, delivered_at,
                    attempts, next_attempt_at, stopped, published_head, published_at, reason
             FROM pr_draft_publications WHERE pr_url = ?1",
            params![pr_url],
            |row| {
                Ok(DraftPublication {
                    pr_url: row.get(0)?,
                    work_item_id: row.get(1)?,
                    manual: row.get(2)?,
                    delivered_head: row.get(3)?,
                    delivered_execution_id: row.get(4)?,
                    delivered_at: row.get(5)?,
                    attempts: row.get(6)?,
                    next_attempt_at: row.get(7)?,
                    stopped: row.get(8)?,
                    published_head: row.get(9)?,
                    published_at: row.get(10)?,
                    reason: row.get(11)?,
                })
            },
        )
        .optional()?)
}

pub(super) fn audit(conn: &Connection, work_item_id: &str, property: &str, pr_url: &str, basis: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
         VALUES (?1, ?2, ?3, 'engine', strftime('%s','now'), ?4)",
        params![work_item_id, property, pr_url, basis],
    )?;
    Ok(())
}

/// Record a draft audit row at an explicit `changed_at` epoch-second string
/// (used by late ownership adoption so history uses the first `pr_url` binding
/// time rather than the adoption time).
fn audit_at(
    conn: &Connection,
    work_item_id: &str,
    property: &str,
    pr_url: &str,
    basis: &str,
    changed_at: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
         VALUES (?1, ?2, ?3, 'engine', ?4, ?5)",
        params![work_item_id, property, pr_url, changed_at, basis],
    )?;
    Ok(())
}

/// First `pr_url` binding time for `work_item_id` and `pr_url`, if recorded.
fn first_pr_binding_time(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT changed_at FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'pr_url' AND new_value = ?2
             ORDER BY id ASC LIMIT 1",
            params![work_item_id, pr_url],
            |r| r.get(0),
        )
        .optional()?)
}

/// Record ownership of `pr_url` inside an open transaction. When `adopted` is
/// true, stamp the `pr_draft_created` audit row with the first `pr_url` binding
/// time if available so late adoption does not show the adoption time as the
/// draft time.
pub(super) fn record_created_in_tx(
    conn: &Connection,
    pr_url: &str,
    work_item_id: &str,
    manual: bool,
    adopted: bool,
) -> Result<bool> {
    let created = conn.execute(
        "INSERT INTO pr_draft_publications (pr_url, work_item_id, manual, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT(pr_url) DO NOTHING",
        params![pr_url, work_item_id, manual, now_string()],
    )? == 1;
    if created {
        if adopted && let Some(bound_at) = first_pr_binding_time(conn, work_item_id, pr_url)? {
            audit_at(
                conn,
                work_item_id,
                DRAFT_CREATED_PROPERTY,
                pr_url,
                "draft_pr_created",
                &bound_at,
            )?;
        } else {
            audit(conn, work_item_id, DRAFT_CREATED_PROPERTY, pr_url, "draft_pr_created")?;
        }
        pr_draft_state::set(conn, pr_url, work_item_id, true)?;
    } else if manual {
        conn.execute(
            "UPDATE pr_draft_publications SET manual = 1, updated_at = ?2 WHERE pr_url = ?1",
            params![pr_url, now_string()],
        )?;
    }
    Ok(created)
}

/// Record that an owned PR is no longer a draft inside an open transaction.
pub(super) fn record_published_in_tx(
    conn: &Connection,
    pr_url: &str,
    head: Option<&str>,
    basis: &str,
    now: i64,
) -> Result<bool> {
    let Some(row) = load(conn, pr_url)? else {
        return Ok(false);
    };
    let first = conn.execute(
        "UPDATE pr_draft_publications
         SET published_at = ?2, published_head = ?3, next_attempt_at = NULL, stopped = 0,
             reason = NULL, updated_at = ?2
         WHERE pr_url = ?1 AND published_at IS NULL",
        params![pr_url, now_string(), head],
    )? == 1;
    if first {
        // The answer to the engine's own request may have been lost.
        let basis = if pr_draft_state::mark_ready_sent_within(conn, pr_url, now)? {
            MARKED_READY_BASIS
        } else {
            basis
        };
        audit(conn, &row.work_item_id, DRAFT_PUBLISHED_PROPERTY, pr_url, basis)?;
        pr_draft_state::set(conn, pr_url, &row.work_item_id, false)?;
        // A Trunk merge request held for the draft is now ready to submit.
        conn.execute(
            "UPDATE trunk_merge_intents SET last_trunk_state = ?2, last_trunk_state_at = ?3
             WHERE pr_url = ?1 AND status = 'active' AND last_trunk_state = ?4",
            params![
                pr_url,
                TRUNK_INTENT_AWAITING_RESUBMIT,
                now_string(),
                TRUNK_INTENT_AWAITING_PUBLICATION
            ],
        )?;
    }
    Ok(first)
}

/// Whether an execution of this kind can push commits to the PR.
pub(super) fn pushes_commits(kind: &ExecutionKind) -> bool {
    // Answer and triage agents are not reviewers of the branch, but they work
    // read-only too, so they cannot move its head.
    !kind.never_writes_pr_branch() && !matches!(kind, ExecutionKind::AnswerAgent | ExecutionKind::AutomationTriage)
}

/// Whether the head-observation generation shows `head` was superseded: the
/// owning item's head was written after `generation` was read, and differs.
/// A stored head that merely lags does not count.
fn observation_superseded(conn: &Connection, row: &DraftPublication, head: &str, generation: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM tasks
             WHERE id = ?1 AND deleted_at IS NULL
               AND pr_head_observation_generation != ?2
               AND COALESCE(pr_head_sha, '') NOT IN ('', ?3)
               AND NOT EXISTS (SELECT 1 FROM metadata
                               WHERE key = 'review_batch_head_freshness' AND value = 'false')",
            params![row.work_item_id, generation, head],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn blocker(
    conn: &Connection,
    row: &DraftPublication,
    head: &str,
    generation: i64,
    now: i64,
    declarations_required: bool,
) -> Result<Option<DraftBlocker>> {
    let producer_hold = producer_hold(conn, row, declarations_required)?;
    Ok(if row.published_at.is_some() {
        Some(DraftBlocker::AlreadyPublished)
    } else if row.manual {
        Some(DraftBlocker::Manual)
    } else if row.delivered_head.is_none() {
        Some(DraftBlocker::NotDelivered)
    } else if row.delivered_head.as_deref() != Some(head) {
        Some(DraftBlocker::StaleHead)
    } else if observation_superseded(conn, row, head, generation)? {
        Some(DraftBlocker::StaleObservation)
    } else if producer_hold.is_some() {
        producer_hold
    } else if row.stopped {
        Some(DraftBlocker::Stopped)
    } else if row.next_attempt_at.is_some_and(|at| at > now) {
        Some(DraftBlocker::BackingOff)
    } else {
        None
    })
}

type HaltedSignoffAttempt = (String, String, String, Option<i64>, Option<i64>);

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn draft_publication(&self, pr_url: &str) -> Result<Option<DraftPublication>> {
        let conn = self.connect()?;
        load(&conn, pr_url)
    }

    /// Record that the engine created `pr_url` as a draft. Replays and later
    /// runs keep the original owner and delivery; `manual` can only be turned
    /// on. Returns whether ownership was newly recorded.
    pub fn record_draft_pr_created(&self, pr_url: &str, work_item_id: &str, manual: bool) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let created = record_created_in_tx(&tx, pr_url, work_item_id, manual, false)?;
        tx.commit()?;
        Ok(created)
    }

    /// Record late ownership adoption for a draft PR whose opening run did not
    /// report it. Stamps the `pr_draft_created` audit row with the first
    /// `pr_url` binding time when available instead of the adoption time.
    pub fn record_draft_pr_adopted(&self, pr_url: &str, work_item_id: &str, manual: bool) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let created = record_created_in_tx(&tx, pr_url, work_item_id, manual, true)?;
        tx.commit()?;
        Ok(created)
    }

    /// Leave publication of an owned draft to a person. Returns whether the
    /// PR is owned.
    pub fn require_manual_draft_publication(&self, pr_url: &str) -> Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE pr_draft_publications SET manual = 1, updated_at = ?2 WHERE pr_url = ?1",
            params![pr_url, now_string()],
        )? == 1)
    }

    /// Accept `head` as delivered by `execution_id`, or by a person's Merge
    /// press when there is none. A new head starts a fresh retry budget;
    /// replaying the current head changes nothing, except that a Merge press
    /// replaces a run's authority over it. Returns whether the PR is owned.
    pub fn accept_draft_pr_delivery(&self, pr_url: &str, head: &str, execution_id: Option<&str>) -> Result<bool> {
        anyhow::ensure!(!head.is_empty(), "a delivery must name the PR head");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if load(&tx, pr_url)?.is_none() {
            return Ok(false);
        }
        tx.execute(
            "UPDATE pr_draft_publications
             SET delivered_head = ?2, delivered_execution_id = ?3, delivered_at = ?4,
                 attempts = 0, claim_token = claim_token + 1, next_attempt_at = NULL, stopped = 0,
                 reason = NULL, updated_at = ?4
             WHERE pr_url = ?1
               AND (delivered_head IS NOT ?2 OR (?3 IS NULL AND delivered_execution_id IS NOT NULL))",
            params![pr_url, head, execution_id, now_string()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Carry an unpublished draft's delivery forward when the engine itself
    /// moved the PR head (for example a mechanical conflict rebase). Only
    /// advances when `previous_head` matches the delivered head; heads pushed
    /// by hand are never adopted. `declarations_required` is false only when
    /// runs are not asked to declare delivery.
    pub fn advance_draft_pr_delivery_for_engine_rebase(
        &self,
        pr_url: &str,
        previous_head: &str,
        new_head: &str,
        declarations_required: bool,
    ) -> Result<bool> {
        if previous_head.is_empty() || new_head.is_empty() || previous_head == new_head {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(row) = load(&tx, pr_url)? else {
            return Ok(false);
        };
        if row.published_at.is_some() || row.manual {
            return Ok(false);
        }
        let now = now_string();
        if row.delivered_head.as_deref() == Some(previous_head) {
            tx.execute(
                "UPDATE pr_draft_publications
                 SET delivered_head = ?2, attempts = 0, claim_token = claim_token + 1,
                     next_attempt_at = NULL, stopped = 0, reason = NULL, updated_at = ?3
                 WHERE pr_url = ?1 AND published_at IS NULL AND manual = 0 AND delivered_head = ?4",
                params![pr_url, new_head, now, previous_head],
            )?;
            if let Some(execution_id) = row.delivered_execution_id.as_deref() {
                tx.execute(
                    "UPDATE pr_draft_published_heads SET head = ?3
                     WHERE pr_url = ?1 AND execution_id = ?2 AND head = ?4",
                    params![pr_url, execution_id, new_head, previous_head],
                )?;
            }
            tx.commit()?;
            return Ok(true);
        }
        if row.delivered_head.is_none() {
            let producers = super::draft_publication_watch::producer_state_in_tx(
                &tx,
                &row.work_item_id,
                pr_url,
                declarations_required,
            )?;
            if let Some(execution_id) = producers.delivered_by.as_deref()
                && producers.delivered_head.as_deref() == Some(previous_head)
            {
                tx.execute(
                    "UPDATE pr_draft_publications
                     SET delivered_head = ?2, delivered_execution_id = ?3, delivered_at = ?4,
                         attempts = 0, claim_token = claim_token + 1, next_attempt_at = NULL,
                         stopped = 0, reason = NULL, updated_at = ?4
                     WHERE pr_url = ?1 AND published_at IS NULL AND manual = 0 AND delivered_head IS NULL",
                    params![pr_url, new_head, execution_id, now],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO pr_draft_published_heads (pr_url, execution_id, head)
                     VALUES (?1, ?2, ?3)",
                    params![pr_url, execution_id, new_head],
                )?;
                tx.commit()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Carry an unpublished draft's delivery forward after a person approves
    /// the deletion sign-off for a mechanical rebase. The halted attempt
    /// already recorded the pushed head; this advances `delivered_head` from
    /// its pre-rebase head to that pushed head, exactly as if the rebase had
    /// retired normally. The policy is read from the outcome recorded when
    /// the push was halted, so a later flag change cannot alter the result.
    /// Returns whether delivery moved.
    pub fn advance_draft_pr_delivery_after_deletion_signoff(&self, work_item_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let attempt: Option<HaltedSignoffAttempt> = conn
            .query_row(
                "SELECT cr.pr_url, cr.head_sha_before, cr.head_sha_after,
                        json_extract(outcome.value, '$.carry_forward_enabled'),
                        json_extract(outcome.value, '$.declarations_required')
                 FROM conflict_resolutions cr,
                      json_each(COALESCE(cr.ladder_outcomes, '[]')) outcome
                 WHERE cr.work_item_id = ?1
                   AND cr.status = 'succeeded'
                   AND json_extract(outcome.value, '$.outcome') = 'halted_for_signoff'
                   AND NULLIF(cr.head_sha_before, '') IS NOT NULL
                   AND NULLIF(cr.head_sha_after, '') IS NOT NULL
                 ORDER BY cr.created_at DESC, cr.id DESC, outcome.key DESC
                 LIMIT 1",
                params![work_item_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        drop(conn);
        let Some((pr_url, previous_head, new_head, enabled, declarations_required)) = attempt else {
            return Ok(false);
        };
        if enabled == Some(0) {
            return Ok(false);
        }
        self.advance_draft_pr_delivery_for_engine_rebase(
            &pr_url,
            &previous_head,
            &new_head,
            declarations_required != Some(0),
        )
    }

    /// Why an attempt for `head` could not start now, without claiming one.
    pub fn draft_publication_blocker(
        &self,
        pr_url: &str,
        head: &str,
        head_generation: i64,
        now: i64,
        declarations_required: bool,
    ) -> Result<Option<DraftBlocker>> {
        let conn = self.connect()?;
        let Some(row) = load(&conn, pr_url)? else {
            return Ok(Some(DraftBlocker::NotOwned));
        };
        blocker(&conn, &row, head, head_generation, now, declarations_required)
    }

    /// Start one publication attempt for `head` if stored state allows it.
    /// `head_generation` is the owning item's head-observation generation read
    /// before the head was observed. The claim holds other callers off until
    /// `lease_until`, after which a crashed attempt may be retried.
    pub fn claim_draft_publication(
        &self,
        pr_url: &str,
        head: &str,
        head_generation: i64,
        now: i64,
        lease_until: i64,
        declarations_required: bool,
    ) -> Result<DraftClaim> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(row) = load(&tx, pr_url)? else {
            return Ok(DraftClaim::Blocked(DraftBlocker::NotOwned));
        };
        if let Some(blocker) = blocker(&tx, &row, head, head_generation, now, declarations_required)? {
            return Ok(DraftClaim::Blocked(blocker));
        }
        let attempt = row.attempts.saturating_add(1);
        let token = tx.query_row(
            "UPDATE pr_draft_publications
             SET attempts = ?2, next_attempt_at = ?3, claim_token = claim_token + 1, updated_at = ?4
             WHERE pr_url = ?1 RETURNING claim_token",
            params![pr_url, attempt, lease_until, now_string()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(DraftClaim::Claimed { attempt, token })
    }

    /// Record the failure of the claim holding `token`. Returns false, changing
    /// nothing, if a later claim or delivery has replaced it.
    pub fn record_draft_publication_failure(
        &self,
        pr_url: &str,
        token: i64,
        failure: DraftAttemptFailure,
        reason: &str,
    ) -> Result<bool> {
        let (refund, next, stopped) = match failure {
            DraftAttemptFailure::NotSent => (1, None, false),
            DraftAttemptFailure::Defer(at) => (1, Some(at), false),
            DraftAttemptFailure::RetryAt(at) => (0, Some(at), false),
            DraftAttemptFailure::Stop => (0, None, true),
        };
        Ok(self.connect()?.execute(
            "UPDATE pr_draft_publications
             SET attempts = MAX(attempts - ?3, 0), next_attempt_at = ?4, stopped = ?5, reason = ?6, updated_at = ?7
             WHERE pr_url = ?1 AND claim_token = ?2 AND published_at IS NULL",
            params![pr_url, token, refund, next, stopped, reason, now_string()],
        )? == 1)
    }

    /// Record why an unpublished draft is waiting. A stopped draft, or one
    /// backing off, keeps the reason that put it there.
    pub fn set_draft_publication_reason(&self, pr_url: &str, reason: &str, now: i64) -> Result<()> {
        self.connect()?.execute(
            "UPDATE pr_draft_publications SET reason = ?2, updated_at = ?3
             WHERE pr_url = ?1 AND published_at IS NULL AND reason IS NOT ?2
               AND stopped = 0 AND (next_attempt_at IS NULL OR next_attempt_at <= ?4)",
            params![pr_url, reason, now_string(), now],
        )?;
        Ok(())
    }

    /// Record that an owned PR is no longer a draft, whoever published it.
    /// Returns whether this is the first time it was recorded.
    pub fn record_draft_pr_published(&self, pr_url: &str, head: Option<&str>, basis: &str) -> Result<bool> {
        let now = now_string().parse::<i64>().unwrap_or_default();
        self.record_draft_pr_published_at(pr_url, head, basis, now)
    }

    /// Like [`Self::record_draft_pr_published`], evaluating the unanswered
    /// `mark_ready` attribution window against `now` (epoch seconds).
    pub fn record_draft_pr_published_at(
        &self,
        pr_url: &str,
        head: Option<&str>,
        basis: &str,
        now: i64,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let first = record_published_in_tx(&tx, pr_url, head, basis, now)?;
        tx.commit()?;
        Ok(first)
    }
}
