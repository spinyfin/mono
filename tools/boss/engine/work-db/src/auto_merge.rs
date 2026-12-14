//! Append-only automatic merge decisions, PR/repo controls, and conditional
//! acceptance. Standing merge requests keep a separate origin; this module
//! never submits to GitHub or Trunk.
use super::*;
use crate::auto_merge_migration::ACTIVE_STATUSES_SQL;
use crate::merge_intent::{AutomaticMergeIntentOutcome, record_automatic_merge_intent_in_tx};
use boss_github::pr_url::{canonical_pr_url, repo_from_pr_url_lenient};
use boss_protocol::{MERGE_INTENT_INVALIDATED, MERGE_INTENT_REASON_NO_DECISION, MergeIntent};

pub const AUTO_MERGE_VERDICT_PROPOSE: &str = "propose";
pub const AUTO_MERGE_VERDICT_DECLINE: &str = "decline";
pub const AUTO_MERGE_VERDICT_ABSTAIN: &str = "abstain";
pub const AUTO_MERGE_MODE_OBSERVE: &str = "observe";
pub const AUTO_MERGE_MODE_ENFORCE: &str = "enforce";
pub const AUTO_MERGE_SCOPE_PR_VETO: &str = "pr_veto";
pub const AUTO_MERGE_SCOPE_REPO_HOLD: &str = "repo_incident_hold";

pub const AUTO_MERGE_STATUS_PROPOSED: &str = "proposed";
pub const AUTO_MERGE_STATUS_DECLINED: &str = "declined";
pub const AUTO_MERGE_STATUS_ABSTAINED: &str = "abstained";
pub const AUTO_MERGE_STATUS_ACCEPTED: &str = "accepted";
pub const AUTO_MERGE_STATUS_ARMED: &str = "armed";
pub const AUTO_MERGE_STATUS_INVALIDATED: &str = "invalidated";
pub const AUTO_MERGE_STATUS_REVOKED: &str = "revoked";
pub const AUTO_MERGE_STATUS_VETOED: &str = "vetoed";
pub const AUTO_MERGE_STATUS_MERGED: &str = "merged";

pub const AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED: &str = "submission_attempted";
pub const AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN: &str = "submission_uncertain";
pub const AUTO_MERGE_EVENT_SUBMISSION_FAILED: &str = "submission_failed";
pub const AUTO_MERGE_EVENT_DISARM_PENDING: &str = "disarm_pending";
pub const AUTO_MERGE_EVENT_DISARMED: &str = "disarmed";
pub const AUTO_MERGE_EVENT_HEAD_DENIED: &str = "head_denied";
pub const AUTO_MERGE_EVENT_HEAD_DENIAL_CLEARED: &str = "head_denial_cleared";

pub(super) const TRIGGER_DISARM_MIGRATION_ID: &str = "20261214_0600_auto_merge_trigger_disarm";

/// Upgrade `auto_merge_intent_lifecycle` so trigger-driven invalidations (head
/// move, park, changes_requested, blocked, revision, writer events) also move
/// active automatic backend submissions to `disarm_pending` / `boss:withdraw`,
/// and add `github_merge_disarm_baselines` so dequeue confirmation survives
/// retries without altering the legacy `github_merge_intents` table definition.
pub(super) fn migrate_trigger_disarm(conn: &Connection) -> Result<()> {
    let withdraw = crate::trunk_merge_intents::TRUNK_INTENT_WITHDRAW;
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS github_merge_disarm_baselines (
             work_item_id            TEXT NOT NULL,
             pr_url                  TEXT NOT NULL,
             before_removed_event_id TEXT NOT NULL,
             updated_at              TEXT NOT NULL,
             PRIMARY KEY (work_item_id, pr_url)
         );
         DROP TRIGGER IF EXISTS auto_merge_intent_lifecycle;
         CREATE TRIGGER auto_merge_intent_lifecycle
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = 'active'
          AND NEW.origin = 'automatic'
          AND NEW.decision_id IS NOT NULL
          AND NEW.status IS NOT OLD.status
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle
                (decision_id, event, at, reason, intent_id, detail)
            SELECT
                NEW.decision_id,
                CASE NEW.status
                    WHEN 'merged' THEN 'merged'
                    WHEN 'superseded' THEN 'revoked'
                    ELSE 'invalidated'
                END,
                strftime('%s', 'now'),
                NEW.reason,
                NEW.id,
                NEW.detail
            FROM auto_merge_current
            WHERE decision_id = NEW.decision_id
              AND status IN ({ACTIVE_STATUSES_SQL});

            UPDATE auto_merge_current SET
                status = CASE NEW.status
                    WHEN 'merged' THEN 'merged'
                    WHEN 'superseded' THEN 'revoked'
                    ELSE 'invalidated'
                END,
                intent_id = CASE WHEN NEW.status = 'merged' THEN NEW.id ELSE intent_id END,
                updated_at = strftime('%s', 'now')
            WHERE decision_id = NEW.decision_id
              AND status IN ({ACTIVE_STATUSES_SQL});

            INSERT INTO auto_merge_decision_lifecycle
                (decision_id, event, at, reason, intent_id, detail)
            SELECT
                NEW.decision_id,
                'disarm_pending',
                strftime('%s', 'now'),
                NEW.reason,
                NEW.id,
                NEW.detail
            WHERE NEW.status != 'merged'
              AND NOT EXISTS (
                  SELECT 1 FROM merge_intents mi
                  WHERE mi.work_item_id = NEW.work_item_id
                    AND mi.pr_url = NEW.pr_url
                    AND mi.status = 'active'
                    AND mi.origin != 'automatic'
              )
              AND (
                  EXISTS (
                      SELECT 1 FROM github_merge_intents g
                      WHERE g.work_item_id = NEW.work_item_id
                        AND g.pr_url = NEW.pr_url
                        AND g.status = 'active'
                  )
                  OR EXISTS (
                      SELECT 1 FROM trunk_merge_intents tr
                      WHERE tr.work_item_id = NEW.work_item_id
                        AND tr.pr_url = NEW.pr_url
                        AND tr.status = 'active'
                        AND COALESCE(tr.last_trunk_state, '') != '{withdraw}'
                  )
              )
              AND COALESCE((
                  SELECT event FROM auto_merge_decision_lifecycle
                  WHERE decision_id = NEW.decision_id
                  ORDER BY id DESC LIMIT 1
              ), '') != 'disarm_pending';

            UPDATE github_merge_intents
            SET status = 'disarm_pending'
            WHERE NEW.status != 'merged'
              AND work_item_id = NEW.work_item_id
              AND pr_url = NEW.pr_url
              AND status = 'active'
              AND NOT EXISTS (
                  SELECT 1 FROM merge_intents mi
                  WHERE mi.work_item_id = NEW.work_item_id
                    AND mi.pr_url = NEW.pr_url
                    AND mi.status = 'active'
                    AND mi.origin != 'automatic'
              );

            UPDATE trunk_merge_intents
            SET last_trunk_state = '{withdraw}'
            WHERE NEW.status != 'merged'
              AND work_item_id = NEW.work_item_id
              AND pr_url = NEW.pr_url
              AND status = 'active'
              AND COALESCE(last_trunk_state, '') != '{withdraw}'
              AND NOT EXISTS (
                  SELECT 1 FROM merge_intents mi
                  WHERE mi.work_item_id = NEW.work_item_id
                    AND mi.pr_url = NEW.pr_url
                    AND mi.status = 'active'
                    AND mi.origin != 'automatic'
              );
         END;"
    ))?;
    Ok(())
}

/// One per-head authorization-gate denial persisted in the decision lifecycle
/// ledger until GitHub accepts the restoration `success` status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDeniedHead {
    pub pr_url: String,
    pub decision_id: String,
    pub owner_repo: String,
    pub head_sha: String,
}

/// Visible hold detail written onto a branch-writing execution while the engine
/// waits for an automatic merge submission's backend cancellation to confirm.
pub const WRITER_BARRIER_HOLD_DETAIL: &str =
    "Waiting for automatic merge cancellation to confirm before starting writer.";

const DECISION_COLUMNS: &str = "id, work_item_id, pr_url, head_sha, base_sha, diff_digest,
    policy_version, policy_digest, policy_bytes, criterion_results_json, verdict, category, reason,
    evidence_refs_json, evaluator_session_id, evaluator_model, prompt_version, assessed_at, mode,
    evidence_generation, created_at";

/// Immutable assessment of one PR head under one policy digest.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AutoMergeDecision {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub base_sha: Option<String>,
    pub diff_digest: Option<String>,
    pub policy_version: String,
    pub policy_digest: String,
    pub policy_bytes: String,
    pub criterion_results_json: String,
    pub verdict: String,
    pub category: Option<String>,
    pub reason: Option<String>,
    pub evidence_refs_json: Option<String>,
    pub evaluator_session_id: Option<String>,
    pub evaluator_model: Option<String>,
    pub prompt_version: Option<String>,
    pub assessed_at: String,
    pub mode: String,
    pub evidence_generation: i64,
    pub created_at: String,
}

/// Fields required to append a decision. Identity is `(pr_url, head_sha,
/// policy_digest, evidence_generation)`; a duplicate insert returns the
/// existing row.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RecordAutoMergeDecisionInput {
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub base_sha: Option<String>,
    pub diff_digest: Option<String>,
    pub policy_version: String,
    pub policy_digest: String,
    pub policy_bytes: String,
    pub criterion_results_json: String,
    pub verdict: String,
    pub category: Option<String>,
    pub reason: Option<String>,
    pub evidence_refs_json: Option<String>,
    pub evaluator_session_id: Option<String>,
    pub evaluator_model: Option<String>,
    pub prompt_version: Option<String>,
    pub mode: String,
    pub evidence_generation: i64,
}

/// Compare-and-swap snapshot the engine captured before calling accept.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct AcceptAutoMergeInput {
    pub decision_id: String,
    pub expected_head_sha: String,
    pub expected_policy_digest: String,
    pub expected_evidence_generation: i64,
    pub expected_veto_generation: i64,
    pub expected_hold_generation: i64,
    pub expected_control_epoch: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoMergeAccept {
    pub intent: MergeIntent,
    pub reused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoMergeAcceptError {
    Stale { field: &'static str },
    Vetoed { generation: i64 },
    RepositoryHold { generation: i64 },
    HumanIntentStands { intent_id: String },
    NotProposable { verdict: String },
    UnknownDecision,
    AlreadyInvalid { status: String },
}

impl std::fmt::Display for AutoMergeAcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stale { field } => write!(f, "automatic merge accept rejected: stale {field}"),
            Self::Vetoed { generation } => {
                write!(f, "automatic merge accept rejected: PR veto generation {generation}")
            }
            Self::RepositoryHold { generation } => {
                write!(
                    f,
                    "automatic merge accept rejected: repository hold generation {generation}"
                )
            }
            Self::HumanIntentStands { intent_id } => {
                write!(f, "automatic merge accept rejected: human request {intent_id} stands")
            }
            Self::NotProposable { verdict } => {
                write!(
                    f,
                    "automatic merge accept rejected: verdict {verdict} is not proposable"
                )
            }
            Self::UnknownDecision => write!(f, "automatic merge accept rejected: unknown decision"),
            Self::AlreadyInvalid { status } => {
                write!(f, "automatic merge accept rejected: decision is {status}")
            }
        }
    }
}

impl std::error::Error for AutoMergeAcceptError {}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AutoMergeCurrent {
    pub pr_url: String,
    pub decision_id: String,
    pub work_item_id: String,
    pub status: String,
    pub evidence_generation: i64,
    pub policy_digest: String,
    pub head_sha: String,
    pub intent_id: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AutoMergeControl {
    pub id: String,
    pub scope_kind: String,
    pub scope_key: String,
    pub generation: i64,
    pub active: bool,
    pub actor: String,
    pub reason: Option<String>,
    pub created_at: String,
    pub cleared_at: Option<String>,
    pub cleared_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoMergeControlSnapshot {
    pub veto: Option<AutoMergeControl>,
    pub hold: Option<AutoMergeControl>,
    pub veto_generation: i64,
    pub hold_generation: i64,
    pub control_epoch: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoMergeLifecycleEvent {
    pub event: String,
    pub at: String,
    pub reason: Option<String>,
    pub intent_id: Option<String>,
    pub detail: Option<String>,
}

/// Summary of one automatic merge revoked by a kill switch, policy update, or
/// repository hold, returned so callers can publish invalidations, kick
/// reconcilers, and reset per-head authorization gate statuses.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RevokedAutoMerge {
    pub work_item_id: String,
    pub product_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub decision_id: Option<String>,
    pub disarm_queued: bool,
}

/// Deterministic local database facts gathered for automatic-merge eligibility
/// and admission on one `(work_item_id, pr_url, head_sha)`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AutoMergeReadinessFacts {
    pub work_item_id: String,
    pub product_id: String,
    pub pr_url: String,
    pub is_root_item: bool,
    pub root_kind: String,
    pub project_id: Option<String>,
    pub effort_level: Option<String>,
    pub task_status: String,
    pub parked: bool,
    pub deleted: bool,
    pub blocked_reason: Option<String>,
    pub review_required_state: Option<String>,
    pub repo_remote_url: Option<String>,
    pub merge_mechanism: Option<String>,
    pub stored_pr_url: Option<String>,
    pub pr_head_sha: Option<String>,
    pub evidence_generation: i64,
    pub unique_live_pr_owner: bool,
    pub exact_head_clean_review: bool,
    pub has_live_review_batch: bool,
    pub has_unresolved_review_findings: bool,
    pub has_open_owner_question: bool,
    pub has_blocking_attention: bool,
    pub has_live_writer_or_revision: bool,
    pub has_pending_remediation: bool,
    pub has_ci_fix_repair: bool,
    pub has_conflict_repair: bool,
    pub has_active_human_intent: bool,
    pub controls: AutoMergeControlSnapshot,
}

fn map_decision(row: &Row<'_>) -> rusqlite::Result<AutoMergeDecision> {
    Ok(AutoMergeDecision {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        pr_url: row.get(2)?,
        head_sha: row.get(3)?,
        base_sha: row.get(4)?,
        diff_digest: row.get(5)?,
        policy_version: row.get(6)?,
        policy_digest: row.get(7)?,
        policy_bytes: row.get(8)?,
        criterion_results_json: row.get(9)?,
        verdict: row.get(10)?,
        category: row.get(11)?,
        reason: row.get(12)?,
        evidence_refs_json: row.get(13)?,
        evaluator_session_id: row.get(14)?,
        evaluator_model: row.get(15)?,
        prompt_version: row.get(16)?,
        assessed_at: row.get(17)?,
        mode: row.get(18)?,
        evidence_generation: row.get(19)?,
        created_at: row.get(20)?,
    })
}

fn map_current(row: &Row<'_>) -> rusqlite::Result<AutoMergeCurrent> {
    Ok(AutoMergeCurrent {
        pr_url: row.get(0)?,
        decision_id: row.get(1)?,
        work_item_id: row.get(2)?,
        status: row.get(3)?,
        evidence_generation: row.get(4)?,
        policy_digest: row.get(5)?,
        head_sha: row.get(6)?,
        intent_id: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn map_control(row: &Row<'_>) -> rusqlite::Result<AutoMergeControl> {
    let active: i64 = row.get(4)?;
    Ok(AutoMergeControl {
        id: row.get(0)?,
        scope_kind: row.get(1)?,
        scope_key: row.get(2)?,
        generation: row.get(3)?,
        active: active != 0,
        actor: row.get(5)?,
        reason: row.get(6)?,
        created_at: row.get(7)?,
        cleared_at: row.get(8)?,
        cleared_by: row.get(9)?,
    })
}

fn canonicalize_pr(pr_url: &str) -> Result<String> {
    canonical_pr_url(pr_url).context("PR URL is not a canonical GitHub pull request")
}

fn repo_scope_key(pr_url: &str) -> Result<String> {
    repo_from_pr_url_lenient(pr_url)
        .map(|slug| slug.to_lowercase())
        .context("PR URL has no repository identity")
}

fn status_for_verdict(verdict: &str) -> &'static str {
    match verdict {
        AUTO_MERGE_VERDICT_DECLINE => AUTO_MERGE_STATUS_DECLINED,
        AUTO_MERGE_VERDICT_ABSTAIN => AUTO_MERGE_STATUS_ABSTAINED,
        _ => AUTO_MERGE_STATUS_PROPOSED,
    }
}

fn query_decision(conn: &Connection, id: &str) -> Result<Option<AutoMergeDecision>> {
    conn.query_row(
        &format!("SELECT {DECISION_COLUMNS} FROM auto_merge_decisions WHERE id = ?1"),
        [id],
        map_decision,
    )
    .optional()
    .map_err(Into::into)
}

fn query_decision_by_identity(
    conn: &Connection,
    pr_url: &str,
    head_sha: &str,
    policy_digest: &str,
    evidence_generation: i64,
) -> Result<Option<AutoMergeDecision>> {
    conn.query_row(
        &format!(
            "SELECT {DECISION_COLUMNS} FROM auto_merge_decisions
             WHERE pr_url = ?1 AND head_sha = ?2 AND policy_digest = ?3 AND evidence_generation = ?4"
        ),
        params![pr_url, head_sha, policy_digest, evidence_generation],
        map_decision,
    )
    .optional()
    .map_err(Into::into)
}

fn query_current(conn: &Connection, pr_url: &str) -> Result<Option<AutoMergeCurrent>> {
    conn.query_row(
        "SELECT pr_url, decision_id, work_item_id, status, evidence_generation, policy_digest,
                head_sha, intent_id, updated_at
         FROM auto_merge_current WHERE pr_url = ?1",
        [pr_url],
        map_current,
    )
    .optional()
    .map_err(Into::into)
}

fn query_control(conn: &Connection, scope_kind: &str, scope_key: &str) -> Result<Option<AutoMergeControl>> {
    conn.query_row(
        "SELECT id, scope_kind, scope_key, generation, active, actor, reason, created_at,
                cleared_at, cleared_by
         FROM auto_merge_controls
         WHERE scope_kind = ?1 AND scope_key = ?2
         ORDER BY generation DESC LIMIT 1",
        params![scope_kind, scope_key],
        map_control,
    )
    .optional()
    .map_err(Into::into)
}

fn control_generation(control: Option<&AutoMergeControl>) -> i64 {
    control.map(|row| row.generation).unwrap_or(0)
}

fn control_epoch(conn: &Connection) -> Result<i64> {
    conn.query_row(
        "SELECT epoch FROM auto_merge_control_epoch WHERE singleton = 1",
        [],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn bump_control_epoch(conn: &Connection) -> Result<i64> {
    conn.execute(
        "UPDATE auto_merge_control_epoch SET epoch = epoch + 1 WHERE singleton = 1",
        [],
    )?;
    control_epoch(conn)
}

fn append_lifecycle(
    conn: &Connection,
    decision_id: &str,
    event: &str,
    reason: Option<&str>,
    intent_id: Option<&str>,
    detail: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO auto_merge_decision_lifecycle
            (decision_id, event, at, reason, intent_id, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![decision_id, event, now_string(), reason, intent_id, detail],
    )?;
    Ok(())
}

fn upsert_current(
    conn: &Connection,
    pr_url: &str,
    decision: &AutoMergeDecision,
    status: &str,
    intent_id: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO auto_merge_current
            (pr_url, decision_id, work_item_id, status, evidence_generation, policy_digest,
             head_sha, intent_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(pr_url) DO UPDATE SET
            decision_id = excluded.decision_id,
            work_item_id = excluded.work_item_id,
            status = excluded.status,
            evidence_generation = excluded.evidence_generation,
            policy_digest = excluded.policy_digest,
            head_sha = excluded.head_sha,
            intent_id = excluded.intent_id,
            updated_at = excluded.updated_at",
        params![
            pr_url,
            decision.id,
            decision.work_item_id,
            status,
            decision.evidence_generation,
            decision.policy_digest,
            decision.head_sha,
            intent_id,
            now_string()
        ],
    )?;
    Ok(())
}

fn snapshot_for_pr(conn: &Connection, pr_url: &str) -> Result<AutoMergeControlSnapshot> {
    let canonical = canonicalize_pr(pr_url)?;
    let repo = repo_scope_key(pr_url)?;
    let veto = query_control(conn, AUTO_MERGE_SCOPE_PR_VETO, &canonical)?;
    let hold = query_control(conn, AUTO_MERGE_SCOPE_REPO_HOLD, &repo)?;
    Ok(AutoMergeControlSnapshot {
        veto_generation: control_generation(veto.as_ref()),
        hold_generation: control_generation(hold.as_ref()),
        veto,
        hold,
        control_epoch: control_epoch(conn)?,
    })
}

fn write_control(
    conn: &Connection,
    scope_kind: &str,
    scope_key: &str,
    active: bool,
    actor: &str,
    reason: Option<&str>,
) -> Result<Option<AutoMergeControl>> {
    let current = query_control(conn, scope_kind, scope_key)?;
    if let Some(row) = current.as_ref()
        && row.active == active
    {
        return Ok(Some(row.clone()));
    }
    if current.is_none() && !active {
        return Ok(None);
    }
    let generation = control_generation(current.as_ref()) + 1;
    let now = now_string();
    if current.is_some() {
        conn.execute(
            "UPDATE auto_merge_controls SET active = 0
             WHERE scope_kind = ?1 AND scope_key = ?2 AND active = 1",
            params![scope_kind, scope_key],
        )?;
    }
    let id = next_id("amc");
    conn.execute(
        "INSERT INTO auto_merge_controls
            (id, scope_kind, scope_key, generation, active, actor, reason, created_at,
             cleared_at, cleared_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            scope_kind,
            scope_key,
            generation,
            i64::from(active),
            actor,
            reason,
            now,
            (!active).then_some(now.as_str()),
            (!active).then_some(actor)
        ],
    )?;
    bump_control_epoch(conn)?;
    query_control(conn, scope_kind, scope_key)
}

fn has_active_non_automatic_intent(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_intents
         WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND origin != ?3)",
        params![work_item_id, pr_url, crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn latest_lifecycle_event(conn: &Connection, decision_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT event FROM auto_merge_decision_lifecycle WHERE decision_id = ?1 ORDER BY id DESC LIMIT 1",
        [decision_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

fn decision_has_pending_disarm_lifecycle(conn: &Connection, decision_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM auto_merge_decision_lifecycle l
            WHERE l.decision_id = ?1 AND l.event = ?2
              AND NOT EXISTS (
                  SELECT 1 FROM auto_merge_decision_lifecycle l2
                  WHERE l2.decision_id = ?1 AND l2.id > l.id AND l2.event IN (?3, ?4)
              )
        )",
        params![
            decision_id,
            AUTO_MERGE_EVENT_DISARM_PENDING,
            AUTO_MERGE_EVENT_DISARMED,
            AUTO_MERGE_STATUS_MERGED,
        ],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

fn decision_has_unreconciled_submission(conn: &Connection, decision_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM auto_merge_decision_lifecycle l
            WHERE l.decision_id = ?1 AND l.event IN (?2, ?3)
              AND NOT EXISTS (
                  SELECT 1 FROM auto_merge_decision_lifecycle l2
                  WHERE l2.decision_id = ?1 AND l2.id > l.id AND l2.event IN (?4, ?5, ?6, ?7)
              )
        )",
        params![
            decision_id,
            AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED,
            AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN,
            AUTO_MERGE_STATUS_ARMED,
            AUTO_MERGE_EVENT_SUBMISSION_FAILED,
            AUTO_MERGE_EVENT_DISARMED,
            AUTO_MERGE_STATUS_MERGED,
        ],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Transition any active automatic-origin GitHub or Trunk submission into a
/// durable backend withdrawal obligation (`disarm_pending` / `boss:withdraw`),
/// leaving human/unknown requests untouched.
fn enqueue_automatic_submission_disarm_in_tx(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
    decision_id: Option<&str>,
    intent_id: Option<&str>,
    reason: &str,
    detail: Option<&str>,
) -> Result<bool> {
    if has_active_non_automatic_intent(conn, work_item_id, pr_url)? {
        return Ok(false);
    }
    let gh_queued = conn.execute(
        "UPDATE github_merge_intents SET status = 'disarm_pending'
         WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
        params![work_item_id, pr_url],
    )? > 0;
    let trunk_active_matches_pr: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM trunk_merge_intents
         WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active')",
        params![work_item_id, pr_url],
        |row| row.get(0),
    )?;
    let trunk_queued = if trunk_active_matches_pr {
        crate::trunk_merge_intents::mark_active_trunk_intent_withdraw_in_tx(conn, work_item_id)?
    } else {
        false
    };
    if gh_queued || trunk_queued {
        conn.execute(
            "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
             WHERE id = ?1 AND merge_queue_state = 'queued'",
            [work_item_id],
        )?;
        if let Some(decision_id) = decision_id
            && latest_lifecycle_event(conn, decision_id)?.as_deref() != Some(AUTO_MERGE_EVENT_DISARM_PENDING)
        {
            append_lifecycle(
                conn,
                decision_id,
                AUTO_MERGE_EVENT_DISARM_PENDING,
                Some(reason),
                intent_id,
                detail,
            )?;
        }
        return Ok(true);
    }
    Ok(false)
}

fn invalidate_current_for_pr(
    conn: &Connection,
    pr_url: &str,
    event: &str,
    reason: &str,
    detail: Option<&str>,
) -> Result<bool> {
    let Some(current) = query_current(conn, pr_url)? else {
        return Ok(false);
    };
    if matches!(
        current.status.as_str(),
        AUTO_MERGE_STATUS_INVALIDATED
            | AUTO_MERGE_STATUS_REVOKED
            | AUTO_MERGE_STATUS_VETOED
            | AUTO_MERGE_STATUS_MERGED
            | AUTO_MERGE_STATUS_DECLINED
            | AUTO_MERGE_STATUS_ABSTAINED
    ) {
        return Ok(false);
    }
    let was_accepted_or_armed = matches!(
        current.status.as_str(),
        AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
    );
    append_lifecycle(
        conn,
        &current.decision_id,
        event,
        Some(reason),
        current.intent_id.as_deref(),
        detail,
    )?;
    conn.execute(
        "UPDATE auto_merge_current SET status = ?2, updated_at = ?3 WHERE pr_url = ?1",
        params![pr_url, event, now_string()],
    )?;
    let ended_auto_intent = crate::merge_intent::end_automatic_origin_in_tx(
        conn,
        &current.work_item_id,
        pr_url,
        &crate::merge_intent::MergeIntentEnd {
            status: MERGE_INTENT_INVALIDATED,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some(detail.unwrap_or("Automatic merge ended.").to_owned()),
            decided_head_sha: None,
        },
    )?;
    if was_accepted_or_armed || ended_auto_intent {
        enqueue_automatic_submission_disarm_in_tx(
            conn,
            &current.work_item_id,
            pr_url,
            Some(&current.decision_id),
            current.intent_id.as_deref(),
            reason,
            detail,
        )?;
    }
    Ok(true)
}

pub(crate) fn set_auto_merge_pr_veto_in_tx(
    conn: &Connection,
    pr_url: &str,
    actor: &str,
    reason: Option<&str>,
) -> Result<Option<AutoMergeControl>> {
    let canonical = canonicalize_pr(pr_url)?;
    let control = write_control(conn, AUTO_MERGE_SCOPE_PR_VETO, &canonical, true, actor, reason)?;
    invalidate_current_for_pr(
        conn,
        &canonical,
        AUTO_MERGE_STATUS_VETOED,
        "pr_veto",
        Some("Automatic merge cancelled by owner."),
    )?;
    Ok(control)
}

/// Resolve the root work item id of `work_item_id` (walking `parent_task_id`
/// for revisions so a revision writer enforces the barrier against its root PR).
fn resolve_chain_root_id(conn: &Connection, work_item_id: &str) -> Result<String> {
    let mut current = work_item_id.to_owned();
    for _ in 0..16 {
        let parent: Option<String> = conn
            .query_row("SELECT parent_task_id FROM tasks WHERE id = ?1", [&current], |row| {
                row.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .filter(|id| !id.is_empty());
        match parent {
            Some(parent_id) => current = parent_id,
            None => break,
        }
    }
    Ok(current)
}

/// Enforce the automatic-merge writer barrier inside `claim_execution_in_tx`.
///
/// For any branch-writing execution (`!execution.kind.never_writes_pr_branch()`):
/// 1. Bumps `auto_merge_control_epoch` and invalidates any active automatic
///    decision/intent on the chain root, enqueueing durable GitHub/Trunk
///    cancellation for any active automatic submission.
/// 2. Holds the writer (`Ok(true)`) with visible wait state while any
///    automatic backend cancellation or unreconciled submission is still
///    unconfirmed. Human merges are unaffected.
pub(crate) fn enforce_writer_barrier_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    execution: &WorkExecution,
) -> Result<bool> {
    if execution.kind.never_writes_pr_branch() {
        return Ok(false);
    }
    let root_id = resolve_chain_root_id(conn, &execution.work_item_id)?;
    let mut stmt = conn.prepare(
        "SELECT pr_url, decision_id, status, intent_id
         FROM auto_merge_current
         WHERE work_item_id = ?1",
    )?;
    let rows: Vec<(String, String, String, Option<String>)> = stmt
        .query_map([&root_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    let active_auto_intent_pr: Option<String> = conn
        .query_row(
            "SELECT pr_url FROM merge_intents
             WHERE work_item_id = ?1 AND status = 'active' AND origin = ?2
             LIMIT 1",
            params![root_id, crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC],
            |row| row.get(0),
        )
        .optional()?;

    if rows.is_empty() && active_auto_intent_pr.is_none() {
        return Ok(false);
    }

    bump_control_epoch(conn)?;

    let mut hold_writer = false;
    for (pr_url, decision_id, status, intent_id) in &rows {
        if matches!(
            status.as_str(),
            AUTO_MERGE_STATUS_PROPOSED | AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
        ) {
            invalidate_current_for_pr(
                conn,
                pr_url,
                AUTO_MERGE_STATUS_INVALIDATED,
                "writer_starting",
                Some(crate::auto_merge_migration::WRITER_DETAIL),
            )?;
        } else if !has_active_non_automatic_intent(conn, &root_id, pr_url)? {
            // An `INSERT ON work_executions` trigger may have invalidated the
            // decision before `claim_execution_in_tx` ran, leaving the backend
            // submission active until the writer barrier enqueues withdrawal.
            enqueue_automatic_submission_disarm_in_tx(
                conn,
                &root_id,
                pr_url,
                Some(decision_id),
                intent_id.as_deref(),
                "writer_starting",
                Some(crate::auto_merge_migration::WRITER_DETAIL),
            )?;
        }

        if has_active_non_automatic_intent(conn, &root_id, pr_url)? {
            continue;
        }
        let gh_disarm_pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'disarm_pending')",
            params![root_id, pr_url],
            |row| row.get(0),
        )?;
        let trunk_withdraw_pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM trunk_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND last_trunk_state = ?3)",
            params![root_id, pr_url, crate::trunk_merge_intents::TRUNK_INTENT_WITHDRAW],
            |row| row.get(0),
        )?;
        let pending_disarm =
            (gh_disarm_pending || trunk_withdraw_pending) && decision_has_pending_disarm_lifecycle(conn, decision_id)?;
        let unreconciled_submit = decision_has_unreconciled_submission(conn, decision_id)?;
        if pending_disarm || unreconciled_submit {
            hold_writer = true;
        }
    }

    if let Some(pr_url) = active_auto_intent_pr {
        crate::merge_intent::end_automatic_origin_in_tx(
            conn,
            &root_id,
            &pr_url,
            &crate::merge_intent::MergeIntentEnd {
                status: MERGE_INTENT_INVALIDATED,
                reason: boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
                detail: Some(crate::auto_merge_migration::WRITER_DETAIL.to_owned()),
                decided_head_sha: None,
            },
        )?;
        if enqueue_automatic_submission_disarm_in_tx(
            conn,
            &root_id,
            &pr_url,
            None,
            None,
            "writer_starting",
            Some(crate::auto_merge_migration::WRITER_DETAIL),
        )? {
            hold_writer = true;
        }
    }

    if hold_writer {
        let now = now_string();
        conn.execute(
            "UPDATE work_executions
             SET dispatch_wait_reason = ?2,
                 dispatch_wait_since = COALESCE(dispatch_wait_since, ?3),
                 last_error = ?4
             WHERE id = ?1 AND status = 'ready'",
            params![
                execution.id,
                boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PREFLIGHT_HOLD,
                now,
                WRITER_BARRIER_HOLD_DETAIL,
            ],
        )?;
        if let Some(held) = query_execution(conn, &execution.id)? {
            stage_execution_status_changed(pending, &held);
        }
        return Ok(true);
    }

    // Clear a prior writer-barrier hold message once cancellation has confirmed.
    conn.execute(
        "UPDATE work_executions
         SET dispatch_wait_reason = CASE WHEN dispatch_wait_reason = ?2 AND last_error = ?3 THEN NULL ELSE dispatch_wait_reason END,
             last_error = CASE WHEN last_error = ?3 THEN NULL ELSE last_error END
         WHERE id = ?1 AND status = 'ready'",
        params![
            execution.id,
            boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PREFLIGHT_HOLD,
            WRITER_BARRIER_HOLD_DETAIL,
        ],
    )?;
    Ok(false)
}

fn task_is_admissible(conn: &Connection, decision: &AutoMergeDecision) -> Result<bool> {
    let live_revision = crate::live_chain_writer_sql("r");
    let revision_writer = crate::pr_terminal_watch::unfinished_writer_exists_sql("r.id");
    let read_only = crate::pr_terminal_watch::READ_ONLY_EXECUTION_KINDS_SQL;
    let terminal = crate::recurring_read_indexes::terminal_execution_statuses_sql();
    let facts: Option<(Option<String>, bool)> = conn
        .query_row(
            &format!(
                "SELECT pr_url, status = 'in_review' AND parked_at IS NULL AND deleted_at IS NULL
                    AND COALESCE(review_required_state, '') != 'changes_requested'
                    AND NOT EXISTS (SELECT 1 FROM tasks r WHERE r.parent_task_id = tasks.id AND r.kind = 'revision'
                        AND ((r.deleted_at IS NULL AND ({live_revision} OR {revision_writer}))
                            OR CAST(r.created_at AS INTEGER) > CAST(?2 AS INTEGER)
                            OR CAST(r.updated_at AS INTEGER) > CAST(?2 AS INTEGER)))
                    AND NOT EXISTS (SELECT 1 FROM work_executions e WHERE e.work_item_id = tasks.id AND e.kind NOT IN ({read_only})
                        AND (e.status NOT IN ({terminal})
                            OR CAST(e.created_at AS INTEGER) > CAST(?2 AS INTEGER)
                            OR CAST(e.finished_at AS INTEGER) > CAST(?2 AS INTEGER)))
                 FROM tasks WHERE id = ?1"
            ),
            params![decision.work_item_id, decision.assessed_at],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(facts.is_some_and(|(url, admissible)| {
        admissible && url.as_deref().and_then(canonical_pr_url).as_deref() == Some(decision.pr_url.as_str())
    }))
}

fn observation_facts(conn: &Connection, work_item_id: &str) -> Result<(Option<String>, i64)> {
    conn.query_row(
        "SELECT NULLIF(pr_head_sha, ''), COALESCE(pr_head_observation_generation, 0)
         FROM tasks WHERE id = ?1",
        [work_item_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .map_err(Into::into)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Append an immutable assessment. A second insert of the same PR head,
    /// policy digest, and evidence generation returns the stored row.
    pub fn record_auto_merge_decision(&self, input: RecordAutoMergeDecisionInput) -> Result<AutoMergeDecision> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let recorded = record_auto_merge_decision_in_tx(&tx, input)?;
        tx.commit()?;
        Ok(recorded)
    }

    pub fn auto_merge_decision(&self, id: &str) -> Result<Option<AutoMergeDecision>> {
        let conn = self.connect()?;
        query_decision(&conn, id)
    }

    pub fn current_auto_merge(&self, pr_url: &str) -> Result<Option<AutoMergeCurrent>> {
        let conn = self.connect()?;
        let canonical = canonicalize_pr(pr_url)?;
        query_current(&conn, &canonical)
    }

    /// Indexed active/current rows, so a restart scan does not read history.
    pub fn list_current_auto_merge(&self) -> Result<Vec<AutoMergeCurrent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT pr_url, decision_id, work_item_id, status, evidence_generation, policy_digest,
                    head_sha, intent_id, updated_at
             FROM auto_merge_current
             WHERE status IN ({ACTIVE_STATUSES_SQL})
             ORDER BY updated_at"
        ))?;
        let rows = stmt.query_map([], map_current)?;
        collect_rows(rows)
    }

    pub fn auto_merge_lifecycle(&self, decision_id: &str) -> Result<Vec<AutoMergeLifecycleEvent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT event, at, reason, intent_id, detail
             FROM auto_merge_decision_lifecycle WHERE decision_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([decision_id], |row| {
            Ok(AutoMergeLifecycleEvent {
                event: row.get(0)?,
                at: row.get(1)?,
                reason: row.get(2)?,
                intent_id: row.get(3)?,
                detail: row.get(4)?,
            })
        })?;
        collect_rows(rows)
    }

    pub fn auto_merge_controls_for_pr(&self, pr_url: &str) -> Result<AutoMergeControlSnapshot> {
        let conn = self.connect()?;
        snapshot_for_pr(&conn, pr_url)
    }

    pub fn set_auto_merge_pr_veto(&self, pr_url: &str, actor: &str, reason: Option<&str>) -> Result<AutoMergeControl> {
        self.write_pr_control(
            pr_url,
            AUTO_MERGE_SCOPE_PR_VETO,
            true,
            actor,
            reason,
            AUTO_MERGE_STATUS_VETOED,
        )?
        .context("active veto missing after write")
    }

    pub fn clear_auto_merge_pr_veto(&self, pr_url: &str, actor: &str) -> Result<Option<AutoMergeControl>> {
        self.write_pr_control(
            pr_url,
            AUTO_MERGE_SCOPE_PR_VETO,
            false,
            actor,
            None,
            AUTO_MERGE_STATUS_INVALIDATED,
        )
    }

    pub fn set_auto_merge_repo_hold(
        &self,
        pr_url: &str,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<AutoMergeControl> {
        self.write_repo_control(pr_url, true, actor, reason)?
            .context("active hold missing after write")
    }

    pub fn clear_auto_merge_repo_hold(&self, pr_url: &str, actor: &str) -> Result<Option<AutoMergeControl>> {
        self.write_repo_control(pr_url, false, actor, None)
    }

    pub fn merge_intent_origin(&self, intent_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        conn.query_row("SELECT origin FROM merge_intents WHERE id = ?1", [intent_id], |row| {
            row.get(0)
        })
        .optional()
        .map_err(Into::into)
    }

    pub fn invalidate_auto_merge_for_pr(&self, pr_url: &str, reason: &str, detail: Option<&str>) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        let changed = invalidate_current_for_pr(&tx, &canonical, AUTO_MERGE_STATUS_INVALIDATED, reason, detail)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Increment the monotonic engine control epoch so any in-flight automatic
    /// admission CAS snapshot captured earlier fails cleanly.
    pub fn bump_auto_merge_control_epoch(&self) -> Result<i64> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let epoch = bump_control_epoch(&tx)?;
        tx.commit()?;
        Ok(epoch)
    }

    /// Record `submission_attempted` immediately before calling GitHub or Trunk.
    /// Returns `Ok(false)` when authorization was concurrently revoked or
    /// invalidated, telling the caller not to issue the external submission.
    pub fn record_auto_merge_submission_attempted(
        &self,
        decision_id: &str,
        intent_id: &str,
        backend: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let still_valid: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM auto_merge_current c
                JOIN merge_intents mi ON mi.id = ?2
                WHERE c.decision_id = ?1
                  AND c.status IN (?3, ?4)
                  AND mi.status = 'active'
                  AND mi.origin = ?5
            )",
            params![
                decision_id,
                intent_id,
                AUTO_MERGE_STATUS_ACCEPTED,
                AUTO_MERGE_STATUS_ARMED,
                crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC,
            ],
            |row| row.get(0),
        )?;
        if !still_valid {
            tx.commit()?;
            return Ok(false);
        }
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED,
            Some(backend),
            Some(intent_id),
            None,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Atomically record GitHub automatic-merge arming (or immediate squash
    /// merge) together with its `github_merge_intents` tracking row in one
    /// write transaction so a crash cannot leave an armed decision without a
    /// tracking row to disarm.
    #[allow(clippy::too_many_arguments)]
    pub fn record_github_auto_merge_armed(
        &self,
        decision_id: &str,
        intent_id: &str,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
        receipt_desc: &str,
        queue_detail: &str,
        merged_immediately: bool,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        if !merged_immediately {
            let still_valid: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM auto_merge_current c
                    JOIN merge_intents mi ON mi.id = ?2
                    WHERE c.decision_id = ?1
                      AND c.status IN (?3, ?4)
                      AND mi.status = 'active'
                      AND mi.origin = ?5
                )",
                params![
                    decision_id,
                    intent_id,
                    AUTO_MERGE_STATUS_ACCEPTED,
                    AUTO_MERGE_STATUS_ARMED,
                    crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC,
                ],
                |row| row.get(0),
            )?;
            if !still_valid {
                tx.commit()?;
                return Ok(false);
            }
        }
        let now = now_string();
        let next_status = if merged_immediately {
            AUTO_MERGE_STATUS_MERGED
        } else {
            AUTO_MERGE_STATUS_ARMED
        };
        tx.execute(
            "UPDATE auto_merge_current SET status = ?2, updated_at = ?3 WHERE decision_id = ?1",
            params![decision_id, next_status, now],
        )?;
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_STATUS_ARMED,
            None,
            Some(intent_id),
            Some(receipt_desc),
        )?;
        let _ = crate::github_merge_intents::record_github_merge_intent_in_tx(
            &tx,
            &crate::github_merge_intents::GithubMergeIntentInsertInput::builder()
                .work_item_id(work_item_id)
                .pr_url(&canonical)
                .head_sha(head_sha)
                .build(),
            queue_detail,
        )?;
        if merged_immediately {
            tx.execute(
                "UPDATE github_merge_intents
                 SET status = 'merged', retired_at = ?3
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                params![work_item_id, canonical, now],
            )?;
            tx.execute(
                "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
                 WHERE id = ?1 AND merge_queue_state = 'queued'",
                [work_item_id],
            )?;
            append_lifecycle(
                &tx,
                decision_id,
                AUTO_MERGE_STATUS_MERGED,
                Some("merged_immediately"),
                Some(intent_id),
                Some(receipt_desc),
            )?;
            crate::merge_intent::end_automatic_origin_in_tx(
                &tx,
                work_item_id,
                &canonical,
                &crate::merge_intent::MergeIntentEnd {
                    status: boss_protocol::MERGE_INTENT_MERGED,
                    reason: boss_protocol::MERGE_INTENT_REASON_MERGED,
                    detail: Some(receipt_desc.to_owned()),
                    decided_head_sha: Some(head_sha.to_owned()),
                },
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Record that an automatic-merge decision's PR merged, regardless of
    /// whether a disarm was pending, updating `auto_merge_current`, appending
    /// `merged` to the lifecycle ledger, and ending any active automatic intent.
    pub fn record_auto_merge_merged(
        &self,
        work_item_id: &str,
        pr_url: &str,
        decision_id: &str,
        intent_id: Option<&str>,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        let current = query_current(&tx, &canonical)?;
        let Some(current) = current.filter(|c| c.decision_id == decision_id && c.work_item_id == work_item_id) else {
            tx.commit()?;
            return Ok(false);
        };
        let mut changed = false;
        if current.status != AUTO_MERGE_STATUS_MERGED {
            tx.execute(
                "UPDATE auto_merge_current SET status = ?2, updated_at = ?3 WHERE decision_id = ?1",
                params![decision_id, AUTO_MERGE_STATUS_MERGED, now_string()],
            )?;
            append_lifecycle(
                &tx,
                decision_id,
                AUTO_MERGE_STATUS_MERGED,
                Some("pr_merged"),
                intent_id.or(current.intent_id.as_deref()),
                None,
            )?;
            changed = true;
        }
        let ended = crate::merge_intent::end_automatic_origin_in_tx(
            &tx,
            work_item_id,
            &canonical,
            &crate::merge_intent::MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_MERGED,
                reason: boss_protocol::MERGE_INTENT_REASON_MERGED,
                detail: None,
                decided_head_sha: Some(current.head_sha),
            },
        )?;
        tx.commit()?;
        Ok(changed || ended)
    }

    /// Persist a per-head authorization-gate denial in the lifecycle ledger so
    /// restoration survives failed publishes and engine restarts.
    pub fn record_auto_merge_head_denied(&self, decision_id: &str, owner_repo: &str, head_sha: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let already_pending: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM auto_merge_decision_lifecycle l
                WHERE l.decision_id = ?1 AND l.event = ?2 AND l.detail = ?3
                  AND NOT EXISTS (
                      SELECT 1 FROM auto_merge_decision_lifecycle l2
                      WHERE l2.decision_id = ?1 AND l2.event = ?4 AND l2.detail = ?3 AND l2.id > l.id
                  )
            )",
            params![
                decision_id,
                AUTO_MERGE_EVENT_HEAD_DENIED,
                head_sha,
                AUTO_MERGE_EVENT_HEAD_DENIAL_CLEARED,
            ],
            |row| row.get(0),
        )?;
        if !already_pending {
            append_lifecycle(
                &tx,
                decision_id,
                AUTO_MERGE_EVENT_HEAD_DENIED,
                Some(owner_repo),
                None,
                Some(head_sha),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark a persisted per-head authorization-gate denial as cleared ONLY
    /// after GitHub accepts the restoration `success` commit status.
    pub fn record_auto_merge_head_denial_cleared(
        &self,
        decision_id: &str,
        owner_repo: &str,
        head_sha: &str,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_EVENT_HEAD_DENIAL_CLEARED,
            Some(owner_repo),
            None,
            Some(head_sha),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// List every per-head authorization-gate denial whose restoration `success`
    /// status has not yet been confirmed published.
    pub fn auto_merge_denied_heads(&self, pr_url: Option<&str>) -> Result<Vec<PendingDeniedHead>> {
        let conn = self.connect()?;
        let canonical = pr_url.map(canonicalize_pr).transpose()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT d.pr_url, l.decision_id, COALESCE(l.reason, ''), COALESCE(l.detail, '')
             FROM auto_merge_decision_lifecycle l
             JOIN auto_merge_decisions d ON d.id = l.decision_id
             WHERE l.event = ?1
               AND COALESCE(l.detail, '') != ''
               AND (?3 IS NULL OR d.pr_url = ?3)
               AND NOT EXISTS (
                   SELECT 1 FROM auto_merge_decision_lifecycle l2
                   WHERE l2.decision_id = l.decision_id
                     AND l2.event = ?2
                     AND l2.detail = l.detail
                     AND l2.id > l.id
               )
             ORDER BY l.id",
        )?;
        let rows = stmt.query_map(
            params![
                AUTO_MERGE_EVENT_HEAD_DENIED,
                AUTO_MERGE_EVENT_HEAD_DENIAL_CLEARED,
                canonical,
            ],
            |row| {
                Ok(PendingDeniedHead {
                    pr_url: row.get(0)?,
                    decision_id: row.get(1)?,
                    owner_repo: row.get(2)?,
                    head_sha: row.get(3)?,
                })
            },
        )?;
        collect_rows(rows)
    }

    /// List every `auto_merge_current` row (regardless of status: `accepted`,
    /// `revoked`, `invalidated`, `vetoed`, etc.) that has an unresolved
    /// `submission_attempted` or `submission_uncertain` ledger entry.
    pub fn list_unresolved_auto_merge_submissions(&self) -> Result<Vec<AutoMergeCurrent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT c.pr_url, c.decision_id, c.work_item_id, c.status, c.evidence_generation,
                    c.policy_digest, c.head_sha, c.intent_id, c.updated_at
             FROM auto_merge_current c
             WHERE EXISTS (
                 SELECT 1 FROM auto_merge_decision_lifecycle l
                 WHERE l.decision_id = c.decision_id
                   AND l.event IN (?1, ?2)
                   AND NOT EXISTS (
                       SELECT 1 FROM auto_merge_decision_lifecycle l2
                       WHERE l2.decision_id = c.decision_id
                         AND l2.id > l.id
                         AND l2.event IN (?3, ?4, ?5, ?6, ?7)
                   )
             )
             ORDER BY c.updated_at",
        )?;
        let rows = stmt.query_map(
            params![
                AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED,
                AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN,
                AUTO_MERGE_STATUS_ARMED,
                AUTO_MERGE_EVENT_SUBMISSION_FAILED,
                AUTO_MERGE_EVENT_DISARMED,
                AUTO_MERGE_STATUS_MERGED,
                AUTO_MERGE_EVENT_DISARM_PENDING,
            ],
            map_current,
        )?;
        collect_rows(rows)
    }

    /// Whether `(work_item_id, pr_url)` currently has an unresolved automatic
    /// submission awaiting backend reconciliation.
    pub fn has_unresolved_auto_merge_submission(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Ok(canonical) = canonicalize_pr(pr_url) else {
            return Ok(false);
        };
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM auto_merge_current c
                WHERE c.work_item_id = ?1
                  AND c.pr_url = ?2
                  AND EXISTS (
                      SELECT 1 FROM auto_merge_decision_lifecycle l
                      WHERE l.decision_id = c.decision_id
                        AND l.event IN (?3, ?4)
                        AND NOT EXISTS (
                            SELECT 1 FROM auto_merge_decision_lifecycle l2
                            WHERE l2.decision_id = c.decision_id
                              AND l2.id > l.id
                              AND l2.event IN (?5, ?6, ?7, ?8, ?9)
                        )
                  )
            )",
            params![
                work_item_id,
                canonical,
                AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED,
                AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN,
                AUTO_MERGE_STATUS_ARMED,
                AUTO_MERGE_EVENT_SUBMISSION_FAILED,
                AUTO_MERGE_EVENT_DISARMED,
                AUTO_MERGE_STATUS_MERGED,
                AUTO_MERGE_EVENT_DISARM_PENDING,
            ],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Record that an unresolved submission was reconciled against live backend
    /// state and found not submitted. Appends `submission_failed` and ends
    /// active authorization if it is still active (leaving already-revoked or
    /// invalidated statuses intact).
    pub fn record_auto_merge_submission_reconciled_not_submitted(
        &self,
        pr_url: &str,
        decision_id: &str,
        intent_id: Option<&str>,
        reason: &str,
        detail: &str,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_EVENT_SUBMISSION_FAILED,
            Some(reason),
            intent_id,
            Some(detail),
        )?;
        let _ = invalidate_current_for_pr(&tx, &canonical, AUTO_MERGE_STATUS_INVALIDATED, reason, Some(detail))?;
        tx.commit()?;
        Ok(())
    }

    /// Read the persisted pre-dequeue `RemovedFromMergeQueueEvent` id for a
    /// pending GitHub merge-queue disarm. `None` means no dequeue has been
    /// issued for a queued PR yet; `Some("")` means dequeue was issued when no
    /// prior removal event existed.
    pub fn merge_disarm_before_removed_event_id(&self, work_item_id: &str, pr_url: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Ok(canonical) = canonicalize_pr(pr_url) else {
            return Ok(None);
        };
        let has_pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM github_merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'disarm_pending')",
            params![work_item_id, canonical],
            |row| row.get(0),
        )?;
        if !has_pending {
            return Ok(None);
        }
        conn.query_row(
            "SELECT before_removed_event_id FROM github_merge_disarm_baselines
             WHERE work_item_id = ?1 AND pr_url = ?2",
            params![work_item_id, canonical],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Persist the pre-dequeue `RemovedFromMergeQueueEvent` id (using `""` when
    /// none existed before dequeue) once a queued PR receives a dequeue request.
    /// Does not overwrite an already-persisted baseline id on subsequent retries.
    pub fn record_merge_disarm_before_removed_event_id(
        &self,
        work_item_id: &str,
        pr_url: &str,
        before_event_id: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        let value = before_event_id.unwrap_or("");
        tx.execute(
            "INSERT OR IGNORE INTO github_merge_disarm_baselines
                (work_item_id, pr_url, before_removed_event_id, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![work_item_id, canonical, value, now_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Clear any persisted pre-dequeue removal-event baseline once a disarm
    /// obligation completes.
    pub fn clear_merge_disarm_before_removed_event_id(&self, work_item_id: &str, pr_url: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Ok(canonical) = canonicalize_pr(pr_url) else {
            tx.commit()?;
            return Ok(());
        };
        tx.execute(
            "DELETE FROM github_merge_disarm_baselines WHERE work_item_id = ?1 AND pr_url = ?2",
            params![work_item_id, canonical],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record confirmed backend acceptance (`armed`) on `decision_id`.
    /// Returns `Ok(false)` if authorization was concurrently invalidated or
    /// revoked while the external call was in flight (signaling a late success
    /// that must enqueue durable disarm/withdrawal).
    pub fn record_auto_merge_armed(&self, decision_id: &str, intent_id: &str, detail: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let still_valid: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM auto_merge_current c
                JOIN merge_intents mi ON mi.id = ?2
                WHERE c.decision_id = ?1
                  AND c.status IN (?3, ?4)
                  AND mi.status = 'active'
                  AND mi.origin = ?5
            )",
            params![
                decision_id,
                intent_id,
                AUTO_MERGE_STATUS_ACCEPTED,
                AUTO_MERGE_STATUS_ARMED,
                crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC,
            ],
            |row| row.get(0),
        )?;
        if !still_valid {
            tx.commit()?;
            return Ok(false);
        }
        tx.execute(
            "UPDATE auto_merge_current SET status = ?2, updated_at = ?3 WHERE decision_id = ?1",
            params![decision_id, AUTO_MERGE_STATUS_ARMED, now_string()],
        )?;
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_STATUS_ARMED,
            None,
            Some(intent_id),
            Some(detail),
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Record an uncertain backend submission outcome (timeout/transport error)
    /// without blindly retrying or marking failed; restart/sweep reconciliation
    /// resolves it against live backend state.
    pub fn record_auto_merge_submission_uncertain(
        &self,
        decision_id: &str,
        intent_id: &str,
        detail: &str,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN,
            Some("transport_or_timeout"),
            Some(intent_id),
            Some(detail),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record a definitive backend refusal for an automatic submission and end
    /// the accepted decision and automatic intent cleanly.
    pub fn record_auto_merge_submission_failed(
        &self,
        pr_url: &str,
        decision_id: &str,
        intent_id: &str,
        reason: &str,
        detail: &str,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        append_lifecycle(
            &tx,
            decision_id,
            AUTO_MERGE_EVENT_SUBMISSION_FAILED,
            Some(reason),
            Some(intent_id),
            Some(detail),
        )?;
        invalidate_current_for_pr(&tx, &canonical, AUTO_MERGE_STATUS_INVALIDATED, reason, Some(detail))?;
        tx.commit()?;
        Ok(())
    }

    /// Record a confirmed backend disarm (`disarmed` or `merged`) on the
    /// PR's current automatic-merge decision if a disarm was pending.
    pub fn record_auto_merge_disarm_confirmed(&self, work_item_id: &str, pr_url: &str, event: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Ok(canonical) = canonicalize_pr(pr_url) else {
            tx.commit()?;
            return Ok(false);
        };
        let Some(current) = query_current(&tx, &canonical)? else {
            tx.commit()?;
            return Ok(false);
        };
        if current.work_item_id != work_item_id {
            tx.commit()?;
            return Ok(false);
        }
        if !decision_has_pending_disarm_lifecycle(&tx, &current.decision_id)? {
            tx.commit()?;
            return Ok(false);
        }
        append_lifecycle(
            &tx,
            &current.decision_id,
            event,
            Some("backend_cancellation_confirmed"),
            current.intent_id.as_deref(),
            None,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Enqueue durable backend cancellation after a late external submission
    /// succeeded concurrently with revocation/invalidation (or when restart
    /// reconciliation discovers a live backend entry for a revoked decision).
    pub fn enqueue_auto_merge_late_disarm(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
        decision_id: &str,
        detail: &str,
        is_trunk: bool,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        if has_active_non_automatic_intent(&tx, work_item_id, &canonical)? {
            tx.commit()?;
            return Ok(());
        }
        if is_trunk {
            let _ = crate::trunk_merge_intents::mark_active_trunk_intent_withdraw_in_tx(&tx, work_item_id)?;
        } else {
            let existing: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM github_merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status IN ('active', 'disarm_pending'))",
                params![work_item_id, canonical],
                |row| row.get(0),
            )?;
            if existing {
                tx.execute(
                    "UPDATE github_merge_intents SET status = 'disarm_pending'
                     WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                    params![work_item_id, canonical],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO github_merge_intents (id, work_item_id, pr_url, head_sha, status, created_at)
                     VALUES (?1, ?2, ?3, ?4, 'disarm_pending', ?5)",
                    params![next_id("gmi"), work_item_id, canonical, head_sha, now_string()],
                )?;
            }
        }
        tx.execute(
            "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
             WHERE id = ?1 AND merge_queue_state = 'queued'",
            [work_item_id],
        )?;
        if latest_lifecycle_event(&tx, decision_id)?.as_deref() != Some(AUTO_MERGE_EVENT_DISARM_PENDING) {
            append_lifecycle(
                &tx,
                decision_id,
                AUTO_MERGE_EVENT_DISARM_PENDING,
                Some("late_submission_revoked"),
                None,
                Some(detail),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return `true` when any active automatic-merge decision, active
    /// automatic-origin merge intent, or lingering backend submission exists.
    /// Used at engine boot so quiet startups perform zero SQLite writes and
    /// spawn no unnecessary background reconciliation tasks.
    pub fn has_pending_auto_merge_work(&self) -> Result<bool> {
        let conn = self.connect()?;
        let has_current: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM auto_merge_current WHERE status IN ({ACTIVE_STATUSES_SQL}))"),
            [],
            |row| row.get(0),
        )?;
        if has_current {
            return Ok(true);
        }
        let has_intent: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE status = 'active' AND origin = ?1)",
            [crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC],
            |row| row.get(0),
        )?;
        if has_intent {
            return Ok(true);
        }
        let has_lingering: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM auto_merge_current c
                WHERE NOT EXISTS (
                    SELECT 1 FROM merge_intents mi
                    WHERE mi.work_item_id = c.work_item_id
                      AND mi.pr_url = c.pr_url
                      AND mi.status = 'active'
                      AND mi.origin != ?2
                )
                AND (
                    EXISTS (SELECT 1 FROM github_merge_intents g
                            WHERE g.work_item_id = c.work_item_id AND g.pr_url = c.pr_url AND g.status = 'active')
                    OR EXISTS (SELECT 1 FROM trunk_merge_intents tr
                               WHERE tr.work_item_id = c.work_item_id AND tr.pr_url = c.pr_url AND tr.status = 'active'
                                 AND COALESCE(tr.last_trunk_state, '') != ?1)
                )
            )",
            params![
                crate::trunk_merge_intents::TRUNK_INTENT_WITHDRAW,
                crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC,
            ],
            |row| row.get(0),
        )?;
        if has_lingering {
            return Ok(true);
        }
        let has_unresolved: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM auto_merge_current c
                WHERE EXISTS (
                    SELECT 1 FROM auto_merge_decision_lifecycle l
                    WHERE l.decision_id = c.decision_id
                      AND l.event IN (?1, ?2)
                      AND NOT EXISTS (
                          SELECT 1 FROM auto_merge_decision_lifecycle l2
                          WHERE l2.decision_id = c.decision_id
                            AND l2.id > l.id
                            AND l2.event IN (?3, ?4, ?5, ?6, ?7)
                      )
                )
            )",
            params![
                AUTO_MERGE_EVENT_SUBMISSION_ATTEMPTED,
                AUTO_MERGE_EVENT_SUBMISSION_UNCERTAIN,
                AUTO_MERGE_STATUS_ARMED,
                AUTO_MERGE_EVENT_SUBMISSION_FAILED,
                AUTO_MERGE_EVENT_DISARMED,
                AUTO_MERGE_STATUS_MERGED,
                AUTO_MERGE_EVENT_DISARM_PENDING,
            ],
            |row| row.get(0),
        )?;
        if has_unresolved {
            return Ok(true);
        }
        let has_denied_heads: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM auto_merge_decision_lifecycle l
                WHERE l.event = ?1
                  AND COALESCE(l.detail, '') != ''
                  AND NOT EXISTS (
                      SELECT 1 FROM auto_merge_decision_lifecycle l2
                      WHERE l2.decision_id = l.decision_id
                        AND l2.event = ?2
                        AND l2.detail = l.detail
                        AND l2.id > l.id
                  )
            )",
            params![AUTO_MERGE_EVENT_HEAD_DENIED, AUTO_MERGE_EVENT_HEAD_DENIAL_CLEARED],
            |row| row.get(0),
        )?;
        Ok(has_denied_heads)
    }

    /// Live kill-switch stop: bump `auto_merge_control_epoch`, revoke all
    /// active automatic decisions and automatic-origin intents, enqueue durable
    /// GitHub/Trunk cancellation for active automatic submissions, and leave
    /// human/unknown merge requests completely untouched.
    pub fn revoke_all_automatic_merges(&self, reason: &str, detail: &str) -> Result<Vec<RevokedAutoMerge>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        bump_control_epoch(&tx)?;
        let mut revoked = Vec::new();
        let mut seen_prs = std::collections::HashSet::new();

        let mut stmt = tx.prepare(&format!(
            "SELECT c.pr_url, c.decision_id, c.work_item_id, c.head_sha, c.intent_id, COALESCE(t.product_id, '')
             FROM auto_merge_current c
             LEFT JOIN tasks t ON t.id = c.work_item_id
             WHERE c.status IN ({ACTIVE_STATUSES_SQL})"
        ))?;
        let active_current: Vec<(String, String, String, String, Option<String>, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        for (pr_url, decision_id, work_item_id, head_sha, intent_id, product_id) in active_current {
            seen_prs.insert(pr_url.clone());
            append_lifecycle(
                &tx,
                &decision_id,
                AUTO_MERGE_STATUS_REVOKED,
                Some(reason),
                intent_id.as_deref(),
                Some(detail),
            )?;
            tx.execute(
                "UPDATE auto_merge_current SET status = ?2, updated_at = ?3 WHERE pr_url = ?1",
                params![pr_url, AUTO_MERGE_STATUS_REVOKED, now_string()],
            )?;
            crate::merge_intent::end_automatic_origin_in_tx(
                &tx,
                &work_item_id,
                &pr_url,
                &crate::merge_intent::MergeIntentEnd {
                    status: MERGE_INTENT_INVALIDATED,
                    reason: MERGE_INTENT_REASON_NO_DECISION,
                    detail: Some(detail.to_owned()),
                    decided_head_sha: None,
                },
            )?;
            let disarm_queued = enqueue_automatic_submission_disarm_in_tx(
                &tx,
                &work_item_id,
                &pr_url,
                Some(&decision_id),
                intent_id.as_deref(),
                reason,
                Some(detail),
            )? || decision_has_pending_disarm_lifecycle(&tx, &decision_id)?;
            revoked.push(
                RevokedAutoMerge::builder()
                    .work_item_id(work_item_id)
                    .product_id(product_id)
                    .pr_url(pr_url)
                    .head_sha(head_sha)
                    .decision_id(decision_id)
                    .disarm_queued(disarm_queued)
                    .build(),
            );
        }

        // Catch any active automatic-origin `merge_intents` row whose
        // `auto_merge_current` row was already non-active or missing.
        let mut stmt = tx.prepare(
            "SELECT mi.id, mi.work_item_id, mi.pr_url, COALESCE(mi.approved_head_sha, ''), mi.decision_id, COALESCE(t.product_id, '')
             FROM merge_intents mi
             LEFT JOIN tasks t ON t.id = mi.work_item_id
             WHERE mi.status = 'active' AND mi.origin = ?1",
        )?;
        let stray: Vec<(String, String, String, String, Option<String>, String)> = stmt
            .query_map([crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        for (intent_id, work_item_id, pr_url, head_sha, decision_id, product_id) in stray {
            crate::merge_intent::end_by_id(
                &tx,
                &intent_id,
                &crate::merge_intent::MergeIntentEnd {
                    status: MERGE_INTENT_INVALIDATED,
                    reason: MERGE_INTENT_REASON_NO_DECISION,
                    detail: Some(detail.to_owned()),
                    decided_head_sha: None,
                },
            )?;
            let disarm_queued = enqueue_automatic_submission_disarm_in_tx(
                &tx,
                &work_item_id,
                &pr_url,
                decision_id.as_deref(),
                Some(&intent_id),
                reason,
                Some(detail),
            )?;
            if seen_prs.insert(pr_url.clone()) {
                revoked.push(
                    RevokedAutoMerge::builder()
                        .work_item_id(work_item_id)
                        .product_id(product_id)
                        .pr_url(pr_url)
                        .head_sha(head_sha)
                        .maybe_decision_id(decision_id)
                        .disarm_queued(disarm_queued)
                        .build(),
                );
            }
        }

        // Also catch any active backend submission still tied to an already-
        // invalidated automatic decision (for example after a trigger ended
        // `merge_intents` before the kill switch ran).
        let mut stmt = tx.prepare(
            "SELECT c.pr_url, c.decision_id, c.work_item_id, c.head_sha, c.intent_id, COALESCE(t.product_id, '')
             FROM auto_merge_current c
             LEFT JOIN tasks t ON t.id = c.work_item_id
             WHERE (EXISTS (SELECT 1 FROM github_merge_intents g
                            WHERE g.work_item_id = c.work_item_id AND g.pr_url = c.pr_url AND g.status = 'active')
                 OR EXISTS (SELECT 1 FROM trunk_merge_intents tr
                            WHERE tr.work_item_id = c.work_item_id AND tr.pr_url = c.pr_url AND tr.status = 'active'
                              AND COALESCE(tr.last_trunk_state, '') != ?1))",
        )?;
        let lingering: Vec<(String, String, String, String, Option<String>, String)> = stmt
            .query_map([crate::trunk_merge_intents::TRUNK_INTENT_WITHDRAW], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        for (pr_url, decision_id, work_item_id, head_sha, intent_id, product_id) in lingering {
            if has_active_non_automatic_intent(&tx, &work_item_id, &pr_url)? {
                continue;
            }
            let disarm_queued = enqueue_automatic_submission_disarm_in_tx(
                &tx,
                &work_item_id,
                &pr_url,
                Some(&decision_id),
                intent_id.as_deref(),
                reason,
                Some(detail),
            )? || decision_has_pending_disarm_lifecycle(&tx, &decision_id)?;
            if disarm_queued && seen_prs.insert(pr_url.clone()) {
                revoked.push(
                    RevokedAutoMerge::builder()
                        .work_item_id(work_item_id)
                        .product_id(product_id)
                        .pr_url(pr_url)
                        .head_sha(head_sha)
                        .decision_id(decision_id)
                        .disarm_queued(true)
                        .build(),
                );
            }
        }

        tx.commit()?;
        Ok(revoked)
    }

    /// Invalidate active automatic decisions in `repo_slug` whose policy digest
    /// no longer matches `active_policy_digest` (and queue backend cancellation).
    pub fn invalidate_auto_merge_for_policy_change(
        &self,
        repo_slug: &str,
        active_policy_digest: &str,
    ) -> Result<Vec<RevokedAutoMerge>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let target_repo = repo_slug.to_lowercase();
        let mut stmt = tx.prepare(&format!(
            "SELECT c.pr_url, c.decision_id, c.work_item_id, c.head_sha, c.policy_digest, COALESCE(t.product_id, '')
             FROM auto_merge_current c
             LEFT JOIN tasks t ON t.id = c.work_item_id
             WHERE c.status IN ({ACTIVE_STATUSES_SQL})"
        ))?;
        let rows: Vec<(String, String, String, String, String, String)> = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        let mut revoked = Vec::new();
        for (pr_url, decision_id, work_item_id, head_sha, policy_digest, product_id) in rows {
            if repo_scope_key(&pr_url).ok().as_deref() != Some(target_repo.as_str()) {
                continue;
            }
            if policy_digest == active_policy_digest {
                continue;
            }
            let detail = "Automatic merge ended: repository auto-merge policy changed.";
            if invalidate_current_for_pr(
                &tx,
                &pr_url,
                AUTO_MERGE_STATUS_INVALIDATED,
                "policy_changed",
                Some(detail),
            )? {
                let disarm_queued = decision_has_pending_disarm_lifecycle(&tx, &decision_id)?;
                revoked.push(
                    RevokedAutoMerge::builder()
                        .work_item_id(work_item_id)
                        .product_id(product_id)
                        .pr_url(pr_url)
                        .head_sha(head_sha)
                        .decision_id(decision_id)
                        .disarm_queued(disarm_queued)
                        .build(),
                );
            }
        }
        if !revoked.is_empty() {
            bump_control_epoch(&tx)?;
        }
        tx.commit()?;
        Ok(revoked)
    }

    /// Invalidate all active automatic decisions in `repo_slug` when the
    /// repository policy becomes missing, invalid, or unavailable.
    pub fn invalidate_auto_merge_for_repo(
        &self,
        repo_slug: &str,
        reason: &str,
        detail: &str,
    ) -> Result<Vec<RevokedAutoMerge>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let target_repo = repo_slug.to_lowercase();
        let mut stmt = tx.prepare(&format!(
            "SELECT c.pr_url, c.decision_id, c.work_item_id, c.head_sha, COALESCE(t.product_id, '')
             FROM auto_merge_current c
             LEFT JOIN tasks t ON t.id = c.work_item_id
             WHERE c.status IN ({ACTIVE_STATUSES_SQL})"
        ))?;
        let rows: Vec<(String, String, String, String, String)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        let mut revoked = Vec::new();
        for (pr_url, decision_id, work_item_id, head_sha, product_id) in rows {
            if repo_scope_key(&pr_url).ok().as_deref() != Some(target_repo.as_str()) {
                continue;
            }
            if invalidate_current_for_pr(&tx, &pr_url, AUTO_MERGE_STATUS_INVALIDATED, reason, Some(detail))? {
                let disarm_queued = decision_has_pending_disarm_lifecycle(&tx, &decision_id)?;
                revoked.push(
                    RevokedAutoMerge::builder()
                        .work_item_id(work_item_id)
                        .product_id(product_id)
                        .pr_url(pr_url)
                        .head_sha(head_sha)
                        .decision_id(decision_id)
                        .disarm_queued(disarm_queued)
                        .build(),
                );
            }
        }
        if !revoked.is_empty() {
            bump_control_epoch(&tx)?;
        }
        tx.commit()?;
        Ok(revoked)
    }

    /// Return the authorized head SHA when `(work_item_id, pr_url)` currently
    /// has an automatic-origin merge active (and no active human merge intent).
    pub fn active_automatic_merge_head(&self, work_item_id: &str, pr_url: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        let Ok(canonical) = canonicalize_pr(pr_url) else {
            return Ok(None);
        };
        if has_active_non_automatic_intent(&conn, work_item_id, &canonical)? {
            return Ok(None);
        }
        let from_intent: Option<String> = conn
            .query_row(
                "SELECT NULLIF(approved_head_sha, '') FROM merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND origin = ?3",
                params![
                    work_item_id,
                    canonical,
                    crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC
                ],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if from_intent.is_some() {
            return Ok(from_intent);
        }
        conn.query_row(
            &format!(
                "SELECT NULLIF(head_sha, '') FROM auto_merge_current
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status IN ({ACTIVE_STATUSES_SQL})"
            ),
            params![work_item_id, canonical],
            |row| row.get(0),
        )
        .optional()
        .map(Option::flatten)
        .map_err(Into::into)
    }

    /// Whether an active Trunk queue episode for `(work_item_id, pr_url)` is
    /// owned by automatic merge rather than a human click. True whenever no
    /// active non-automatic `merge_intents` stands AND either an active
    /// automatic intent/decision exists or the most recent `merge_intents` row
    /// for `(work_item_id, pr_url)` had `origin = 'automatic'`.
    pub fn is_automatic_trunk_merge(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let Ok(canonical) = canonicalize_pr(pr_url) else {
            return Ok(false);
        };
        if has_active_non_automatic_intent(&conn, work_item_id, &canonical)? {
            return Ok(false);
        }
        let latest_origin: Option<String> = conn
            .query_row(
                "SELECT origin FROM merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2
                 ORDER BY rowid DESC LIMIT 1",
                params![work_item_id, canonical],
                |row| row.get(0),
            )
            .optional()?;
        if latest_origin.as_deref() == Some(crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC) {
            return Ok(true);
        }
        conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM auto_merge_current
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status IN ({ACTIVE_STATUSES_SQL}))"
            ),
            params![work_item_id, canonical],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Mark an active Trunk merge intent for withdrawal without cancelling a
    /// human request, returning whether a withdrawal was stamped.
    pub fn mark_automatic_trunk_intent_withdraw(&self, work_item_id: &str, pr_url: &str, reason: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        if has_active_non_automatic_intent(&tx, work_item_id, &canonical)? {
            tx.commit()?;
            return Ok(false);
        }
        let current = query_current(&tx, &canonical)?;
        let decision_id = current.as_ref().map(|c| c.decision_id.as_str());
        let intent_id = current.as_ref().and_then(|c| c.intent_id.as_deref());
        let queued = enqueue_automatic_submission_disarm_in_tx(
            &tx,
            work_item_id,
            &canonical,
            decision_id,
            intent_id,
            reason,
            Some("Automatic merge ended: Trunk queue episode invalidated."),
        )?;
        tx.commit()?;
        Ok(queued)
    }

    /// Collect all deterministic local DB readiness facts for one PR head in a
    /// single deferred read transaction.
    pub fn auto_merge_readiness_facts(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
    ) -> Result<Option<AutoMergeReadinessFacts>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let canonical = canonicalize_pr(pr_url)?;
        #[derive(bon::Builder)]
        #[builder(on(String, into))]
        struct ReadinessTaskRow {
            root_kind: String,
            project_id: Option<String>,
            effort_level: Option<String>,
            task_status: String,
            parked: bool,
            deleted: bool,
            blocked_reason: Option<String>,
            review_required_state: Option<String>,
            product_id: String,
            repo_remote_url: Option<String>,
            merge_mechanism: Option<String>,
            pr_head_sha: Option<String>,
            evidence_generation: i64,
            stored_pr_url: Option<String>,
        }
        let row = tx
            .query_row(
                "SELECT t.kind, t.project_id, t.effort_level, t.status,
                        t.parked_at IS NOT NULL, t.deleted_at IS NOT NULL,
                        t.blocked_reason, t.review_required_state, t.product_id,
                        COALESCE(NULLIF(TRIM(t.repo_remote_url), ''), NULLIF(TRIM(p.repo_remote_url), '')),
                        p.merge_mechanism,
                        NULLIF(TRIM(t.pr_head_sha), ''),
                        COALESCE(t.pr_head_observation_generation, 0),
                        t.pr_url
                 FROM tasks t
                 LEFT JOIN products p ON p.id = t.product_id
                 WHERE t.id = ?1",
                [work_item_id],
                |r| {
                    Ok(ReadinessTaskRow::builder()
                        .root_kind(r.get::<_, String>(0)?)
                        .maybe_project_id(r.get::<_, Option<String>>(1)?)
                        .maybe_effort_level(r.get::<_, Option<String>>(2)?)
                        .task_status(r.get::<_, String>(3)?)
                        .parked(r.get::<_, bool>(4)?)
                        .deleted(r.get::<_, bool>(5)?)
                        .maybe_blocked_reason(r.get::<_, Option<String>>(6)?)
                        .maybe_review_required_state(r.get::<_, Option<String>>(7)?)
                        .product_id(r.get::<_, String>(8)?)
                        .maybe_repo_remote_url(r.get::<_, Option<String>>(9)?)
                        .maybe_merge_mechanism(r.get::<_, Option<String>>(10)?)
                        .maybe_pr_head_sha(r.get::<_, Option<String>>(11)?)
                        .evidence_generation(r.get::<_, i64>(12)?)
                        .maybe_stored_pr_url(r.get::<_, Option<String>>(13)?)
                        .build())
                },
            )
            .optional()?;
        let Some(ReadinessTaskRow {
            root_kind,
            project_id,
            effort_level,
            task_status,
            parked,
            deleted,
            blocked_reason,
            review_required_state,
            product_id,
            repo_remote_url,
            merge_mechanism,
            pr_head_sha,
            evidence_generation,
            stored_pr_url,
        }) = row
        else {
            return Ok(None);
        };

        let is_root_item = root_kind != "revision";
        let pr_number_pattern = boss_github::pr_url::parse_pr_url_parts(&canonical)
            .map(|(_, _, num)| format!("%/pull/{num}%"))
            .unwrap_or_else(|| canonical.clone());
        let mut other_stmt = tx.prepare(
            "SELECT pr_url FROM tasks
             WHERE id != ?1 AND deleted_at IS NULL AND archived_at IS NULL
               AND kind != 'revision' AND pr_url IS NOT NULL AND pr_url != ''
               AND LOWER(pr_url) LIKE LOWER(?2)",
        )?;
        let other_urls: Vec<String> = other_stmt
            .query_map(params![work_item_id, pr_number_pattern], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        drop(other_stmt);
        let unique_live_pr_owner = !other_urls
            .iter()
            .any(|other| canonical_pr_url(other).as_deref() == Some(canonical.as_str()));

        let exact_head_clean_review: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM pr_review_verdicts v
                WHERE v.work_item_id = ?1
                  AND v.head_sha = ?2
                  AND v.gate_outcome = ?3
                  AND v.findings_count = 0
                  AND v.revision_warranted = 0
            )",
            params![work_item_id, head_sha, crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN],
            |r| r.get(0),
        )?;

        let terminal = crate::recurring_read_indexes::terminal_execution_statuses_sql();
        let has_live_review_batch: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(
                    SELECT 1 FROM pr_review_batches b
                    WHERE b.cycle_root_id = ?1 AND b.phase = 'pre_merge'
                      AND b.status IN ('collecting', 'supervising', 'applying')
                 ) OR EXISTS(
                    SELECT 1 FROM work_executions e
                    WHERE e.work_item_id IN (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1)
                      AND e.kind = 'pr_review'
                      AND e.status NOT IN ({terminal})
                 )"
            ),
            [work_item_id],
            |r| r.get(0),
        )?;

        let has_unresolved_review_findings: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM pr_review_verdicts v
                WHERE v.work_item_id = ?1
                  AND v.head_sha = ?2
                  AND (v.findings_count > 0 OR v.revision_warranted != 0
                       OR v.gate_outcome IN (?3, ?4))
             )",
            params![
                work_item_id,
                head_sha,
                crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
                crate::REVIEW_GATE_OUTCOME_REVISION_CREATION_FAILED,
            ],
            |r| r.get(0),
        )?;

        let has_open_owner_question: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM attention_groups g
                WHERE g.association_task_id IN (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1)
                  AND g.state = 'open'
             ) OR EXISTS(
                SELECT 1 FROM operator_questions q
                WHERE q.work_item_id IN (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1)
                  AND q.status = 'open'
             ) OR EXISTS(
                SELECT 1 FROM pr_review_finding_dispositions d
                WHERE d.work_item_id IN (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1)
                  AND d.triggered_confirmation != 0
                  AND d.owner_answered_at IS NULL
             )",
            [work_item_id],
            |r| r.get(0),
        )?;

        let has_blocking_attention: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM work_attention_items a
                WHERE a.status = 'open'
                  AND (
                      a.work_item_id IN (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1)
                      OR a.execution_id IN (
                          SELECT e.id FROM work_executions e
                          WHERE e.work_item_id IN (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1)
                      )
                  )
             )",
            [work_item_id],
            |r| r.get(0),
        )?;

        let live_revision = crate::live_chain_writer_sql("r");
        let revision_writer = crate::pr_terminal_watch::unfinished_writer_exists_sql("r.id");
        let read_only = crate::pr_terminal_watch::READ_ONLY_EXECUTION_KINDS_SQL;
        let has_live_writer_or_revision: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(
                    SELECT 1 FROM tasks r
                    WHERE r.parent_task_id = ?1 AND r.kind = 'revision'
                      AND r.deleted_at IS NULL AND ({live_revision} OR {revision_writer})
                 ) OR EXISTS(
                    SELECT 1 FROM work_executions e
                    WHERE e.work_item_id = ?1 AND e.kind NOT IN ({read_only})
                      AND e.status NOT IN ({terminal})
                 )"
            ),
            [work_item_id],
            |r| r.get(0),
        )?;

        let has_pending_remediation: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM ci_remediations
                WHERE work_item_id = ?1 AND status IN ('pending', 'running')
             ) OR EXISTS(
                SELECT 1 FROM conflict_resolutions
                WHERE work_item_id = ?1 AND status IN ('pending', 'running')
             )",
            [work_item_id],
            |r| r.get(0),
        )?;

        let has_ci_fix_repair: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM ci_remediations WHERE work_item_id = ?1)
                 OR EXISTS(SELECT 1 FROM tasks r WHERE r.parent_task_id = ?1 AND r.kind = 'revision'
                    AND r.created_via LIKE '{}%')",
                boss_protocol::CREATED_VIA_CI_FIX_PREFIX
            ),
            [work_item_id],
            |r| r.get(0),
        )?;

        let has_conflict_repair: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM conflict_resolutions WHERE work_item_id = ?1)
                 OR EXISTS(SELECT 1 FROM tasks r WHERE r.parent_task_id = ?1 AND r.kind = 'revision'
                    AND r.created_via LIKE '{}%')",
                boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX
            ),
            [work_item_id],
            |r| r.get(0),
        )?;

        let has_active_human_intent = has_active_non_automatic_intent(&tx, work_item_id, &canonical)?;
        let controls = snapshot_for_pr(&tx, &canonical)?;

        Ok(Some(
            AutoMergeReadinessFacts::builder()
                .work_item_id(work_item_id)
                .product_id(product_id)
                .pr_url(canonical)
                .is_root_item(is_root_item)
                .root_kind(root_kind)
                .maybe_project_id(project_id)
                .maybe_effort_level(effort_level)
                .task_status(task_status)
                .parked(parked)
                .deleted(deleted)
                .maybe_blocked_reason(blocked_reason)
                .maybe_review_required_state(review_required_state)
                .maybe_repo_remote_url(repo_remote_url)
                .maybe_merge_mechanism(merge_mechanism)
                .maybe_stored_pr_url(stored_pr_url)
                .maybe_pr_head_sha(pr_head_sha)
                .evidence_generation(evidence_generation)
                .unique_live_pr_owner(unique_live_pr_owner)
                .exact_head_clean_review(exact_head_clean_review)
                .has_live_review_batch(has_live_review_batch)
                .has_unresolved_review_findings(has_unresolved_review_findings)
                .has_open_owner_question(has_open_owner_question)
                .has_blocking_attention(has_blocking_attention)
                .has_live_writer_or_revision(has_live_writer_or_revision)
                .has_pending_remediation(has_pending_remediation)
                .has_ci_fix_repair(has_ci_fix_repair)
                .has_conflict_repair(has_conflict_repair)
                .has_active_human_intent(has_active_human_intent)
                .controls(controls)
                .build(),
        ))
    }

    fn write_pr_control(
        &self,
        pr_url: &str,
        scope_kind: &str,
        active: bool,
        actor: &str,
        reason: Option<&str>,
        event: &str,
    ) -> Result<Option<AutoMergeControl>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let canonical = canonicalize_pr(pr_url)?;
        let control = write_control(&tx, scope_kind, &canonical, active, actor, reason)?;
        if active {
            invalidate_current_for_pr(
                &tx,
                &canonical,
                event,
                "pr_veto",
                Some("Automatic merge cancelled by owner."),
            )?;
        }
        tx.commit()?;
        Ok(control)
    }

    fn write_repo_control(
        &self,
        pr_url: &str,
        active: bool,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<Option<AutoMergeControl>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let repo = repo_scope_key(pr_url)?;
        let control = write_control(&tx, AUTO_MERGE_SCOPE_REPO_HOLD, &repo, active, actor, reason)?;
        if active {
            let mut stmt = tx.prepare(&format!(
                "SELECT pr_url FROM auto_merge_current
                 WHERE status IN ({ACTIVE_STATUSES_SQL})"
            ))?;
            let urls: Vec<String> = stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            for url in urls {
                if repo_scope_key(&url).ok().as_deref() == Some(repo.as_str()) {
                    invalidate_current_for_pr(
                        &tx,
                        &url,
                        AUTO_MERGE_STATUS_INVALIDATED,
                        "repo_incident_hold",
                        Some("Automatic merge ended: the repository is under an incident hold."),
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(control)
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Atomically accept a proposable decision when every compared generation
    /// still matches, and record an automatic-origin standing request.
    /// Storage failures are returned by the outer result; admission verdicts by the inner result.
    pub fn accept_auto_merge_decision(
        &self,
        input: AcceptAutoMergeInput,
    ) -> Result<std::result::Result<AutoMergeAccept, AutoMergeAcceptError>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let accepted = accept_auto_merge_decision_in_tx(&tx, input)?;
        tx.commit()?;
        Ok(accepted)
    }
}

fn record_auto_merge_decision_in_tx(tx: &Connection, input: RecordAutoMergeDecisionInput) -> Result<AutoMergeDecision> {
    anyhow::ensure!(
        matches!(
            input.verdict.as_str(),
            AUTO_MERGE_VERDICT_PROPOSE | AUTO_MERGE_VERDICT_DECLINE | AUTO_MERGE_VERDICT_ABSTAIN
        ),
        "unknown auto-merge verdict {}",
        input.verdict
    );
    anyhow::ensure!(
        matches!(input.mode.as_str(), AUTO_MERGE_MODE_OBSERVE | AUTO_MERGE_MODE_ENFORCE),
        "unknown auto-merge mode {}",
        input.mode
    );
    let pr_url = canonicalize_pr(&input.pr_url)?;
    if let Some(existing) = query_decision_by_identity(
        tx,
        &pr_url,
        &input.head_sha,
        &input.policy_digest,
        input.evidence_generation,
    )? {
        return Ok(existing);
    }
    invalidate_current_for_pr(
        tx,
        &pr_url,
        AUTO_MERGE_STATUS_INVALIDATED,
        "superseded_by_new_decision",
        Some("A newer automatic merge assessment replaced this decision."),
    )?;
    let now = now_string();
    let id = next_id("amd");
    match tx.execute(
        "INSERT INTO auto_merge_decisions
            (id, work_item_id, pr_url, head_sha, base_sha, diff_digest, policy_version, policy_digest,
             policy_bytes, criterion_results_json, verdict, category, reason, evidence_refs_json,
             evaluator_session_id, evaluator_model, prompt_version, assessed_at, mode,
             evidence_generation, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
        params![
            id,
            input.work_item_id,
            pr_url,
            input.head_sha,
            input.base_sha,
            input.diff_digest,
            input.policy_version,
            input.policy_digest,
            input.policy_bytes,
            input.criterion_results_json,
            input.verdict,
            input.category,
            input.reason,
            input.evidence_refs_json,
            input.evaluator_session_id,
            input.evaluator_model,
            input.prompt_version,
            now,
            input.mode,
            input.evidence_generation,
            now
        ],
    ) {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(err, _)) if err.code == rusqlite::ErrorCode::ConstraintViolation => {
            return query_decision_by_identity(
                tx,
                &pr_url,
                &input.head_sha,
                &input.policy_digest,
                input.evidence_generation,
            )?
            .context("duplicate auto-merge decision vanished after unique conflict");
        }
        Err(err) => return Err(err.into()),
    }
    let decision = query_decision(tx, &id)?.context("auto-merge decision vanished after insert")?;
    let status = status_for_verdict(&decision.verdict);
    append_lifecycle(tx, &decision.id, status, decision.reason.as_deref(), None, None)?;
    upsert_current(tx, &pr_url, &decision, status, None)?;
    Ok(decision)
}

fn accept_auto_merge_decision_in_tx(
    tx: &Connection,
    input: AcceptAutoMergeInput,
) -> Result<std::result::Result<AutoMergeAccept, AutoMergeAcceptError>> {
    let decision = query_decision(tx, &input.decision_id)?;
    let Some(decision) = decision else {
        return Ok(Err(AutoMergeAcceptError::UnknownDecision));
    };
    if decision.verdict != AUTO_MERGE_VERDICT_PROPOSE || decision.mode != AUTO_MERGE_MODE_ENFORCE {
        return Ok(Err(AutoMergeAcceptError::NotProposable {
            verdict: format!("{} in {} mode", decision.verdict, decision.mode),
        }));
    }
    let current = query_current(tx, &decision.pr_url)?;
    let Some(current) = current else {
        return Ok(Err(AutoMergeAcceptError::UnknownDecision));
    };
    if current.decision_id != decision.id {
        return Ok(Err(AutoMergeAcceptError::AlreadyInvalid { status: current.status }));
    }
    if !matches!(
        current.status.as_str(),
        AUTO_MERGE_STATUS_PROPOSED | AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
    ) {
        return Ok(Err(AutoMergeAcceptError::AlreadyInvalid { status: current.status }));
    }
    if decision.policy_digest != input.expected_policy_digest {
        return Ok(Err(AutoMergeAcceptError::Stale { field: "policy_digest" }));
    }
    if decision.head_sha != input.expected_head_sha {
        return Ok(Err(AutoMergeAcceptError::Stale { field: "head_sha" }));
    }
    if decision.evidence_generation != input.expected_evidence_generation {
        return Ok(Err(AutoMergeAcceptError::Stale {
            field: "evidence_generation",
        }));
    }
    if !task_is_admissible(tx, &decision)? {
        return Ok(Err(AutoMergeAcceptError::Stale { field: "task_state" }));
    }
    let (head, generation) = observation_facts(tx, &decision.work_item_id)?;
    if head.as_deref() != Some(input.expected_head_sha.as_str()) {
        return Ok(Err(AutoMergeAcceptError::Stale { field: "head_sha" }));
    }
    if generation != input.expected_evidence_generation {
        return Ok(Err(AutoMergeAcceptError::Stale {
            field: "evidence_generation",
        }));
    }
    let snapshot = snapshot_for_pr(tx, &decision.pr_url)?;
    if snapshot.control_epoch != input.expected_control_epoch {
        return Ok(Err(AutoMergeAcceptError::Stale { field: "control_epoch" }));
    }
    if snapshot.veto_generation != input.expected_veto_generation {
        return Ok(Err(AutoMergeAcceptError::Stale {
            field: "veto_generation",
        }));
    }
    if snapshot.hold_generation != input.expected_hold_generation {
        return Ok(Err(AutoMergeAcceptError::Stale {
            field: "hold_generation",
        }));
    }
    if let Some(veto) = snapshot.veto.as_ref().filter(|row| row.active) {
        return Ok(Err(AutoMergeAcceptError::Vetoed {
            generation: veto.generation,
        }));
    }
    if let Some(hold) = snapshot.hold.as_ref().filter(|row| row.active) {
        return Ok(Err(AutoMergeAcceptError::RepositoryHold {
            generation: hold.generation,
        }));
    }
    if matches!(
        current.status.as_str(),
        AUTO_MERGE_STATUS_ACCEPTED | AUTO_MERGE_STATUS_ARMED
    ) && let Some(intent_id) = current.intent_id.as_deref()
        && let Some(intent) = crate::merge_intent::query_intent_by_id(tx, intent_id)?
        && intent.is_active()
    {
        return Ok(Ok(AutoMergeAccept { intent, reused: true }));
    }
    let intent = record_automatic_merge_intent_in_tx(
        tx,
        &decision.work_item_id,
        &decision.pr_url,
        Some(&decision.head_sha),
        &decision.id,
    )?;
    let intent = match intent {
        AutomaticMergeIntentOutcome::Recorded(intent) => *intent,
        AutomaticMergeIntentOutcome::HumanStands(intent_id) => {
            return Ok(Err(AutoMergeAcceptError::HumanIntentStands { intent_id }));
        }
    };
    append_lifecycle(
        tx,
        &decision.id,
        AUTO_MERGE_STATUS_ACCEPTED,
        decision.reason.as_deref(),
        Some(&intent.id),
        None,
    )?;
    upsert_current(
        tx,
        &decision.pr_url,
        &decision,
        AUTO_MERGE_STATUS_ACCEPTED,
        Some(&intent.id),
    )?;
    Ok(Ok(AutoMergeAccept { intent, reused: false }))
}

#[cfg(test)]
#[path = "auto_merge_tests.rs"]
mod tests;
