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
pub const AUTO_MERGE_STATUS_INVALIDATED: &str = "invalidated";
pub const AUTO_MERGE_STATUS_REVOKED: &str = "revoked";
pub const AUTO_MERGE_STATUS_VETOED: &str = "vetoed";
pub const AUTO_MERGE_STATUS_MERGED: &str = "merged";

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
    crate::merge_intent::end_automatic_origin_in_tx(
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
    Ok(true)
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
        AUTO_MERGE_STATUS_PROPOSED | AUTO_MERGE_STATUS_ACCEPTED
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
    if current.status == AUTO_MERGE_STATUS_ACCEPTED
        && let Some(intent_id) = current.intent_id.as_deref()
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
