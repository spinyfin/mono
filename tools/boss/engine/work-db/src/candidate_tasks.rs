//! Shared, transactional intake for optional proposed work. Candidates never dispatch.
use super::*;
use boss_engine_automation_dedup::fingerprint;

pub use boss_protocol::{CandidateOrigin, CandidateTask};

/// Source keys must be stable across retries (for example a proposal id).
/// Product, project, chain and PR are resolved from the origin by the engine.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateIntake {
    pub source_key: String,
    pub work_item_id: String,
    pub name: String,
    pub description: String,
    pub rationale: String,
    pub effort: Option<String>,
    pub work_kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateIntakeOutcome {
    Created(String),
    Merged(String),
    DuplicateTask(String),
    PreviouslyRejected(String),
}

const SELECT: &str = "SELECT id, product_id, project_id, name, description, rationale,
    effort, work_kind, state, rejection_reason, accepted_task_id, created_at, updated_at,
    rejected_at, closure_reason, duplicate_task_id, owner_final FROM candidate_tasks";

pub(crate) fn get_candidate_in_tx(tx: &Connection, id: &str) -> Result<Option<CandidateTask>> {
    Ok(tx
        .query_row(&format!("{SELECT} WHERE id = ?1"), [id], map_candidate)
        .optional()?)
}

/// Origins for one candidate, with PR URL resolved from the origin row then
/// the origin task then the chain root. Shared by the listing API and the
/// reviewer payload so those surfaces cannot drift.
pub(crate) fn candidate_origins_in_tx(conn: &Connection, id: &str) -> Result<Vec<CandidateOrigin>> {
    let mut stmt = conn.prepare(
        "SELECT o.source_key, o.work_item_id, o.chain_root_id,
                COALESCE(o.pr_url, origin.pr_url, root.pr_url), o.rationale, o.created_at
         FROM candidate_origins o
         LEFT JOIN tasks origin ON origin.id = o.work_item_id
         LEFT JOIN tasks root ON root.id = o.chain_root_id
         WHERE o.candidate_id = ?1 ORDER BY o.created_at, o.source_key",
    )?;
    Ok(stmt.query_map([id], map_origin)?.collect::<rusqlite::Result<_>>()?)
}

fn map_origin(row: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateOrigin> {
    Ok(CandidateOrigin {
        source_key: row.get(0)?,
        work_item_id: row.get(1)?,
        chain_root_id: row.get(2)?,
        pr_url: row.get(3)?,
        rationale: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn map_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateTask> {
    Ok(CandidateTask {
        id: row.get(0)?,
        product_id: row.get(1)?,
        project_id: row.get(2)?,
        name: row.get(3)?,
        description: row.get(4)?,
        rationale: row.get(5)?,
        effort: row.get(6)?,
        work_kind: row.get(7)?,
        state: row.get(8)?,
        rejection_reason: row.get(9)?,
        accepted_task_id: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        rejected_at: row.get(13)?,
        closure_reason: row.get(14)?,
        duplicate_task_id: row.get(15)?,
        owner_final: row.get::<_, i64>(16)? != 0,
    })
}

/// Call within an immediate transaction so concurrent producers cannot both
/// pass dedup. Does not create tasks, dependencies, attention groups or executions.
pub fn intake_candidate_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    input: &CandidateIntake,
) -> Result<CandidateIntakeOutcome> {
    anyhow::ensure!(!input.rationale.trim().is_empty(), "candidate rationale is required");
    anyhow::ensure!(!input.name.trim().is_empty(), "candidate name is required");
    anyhow::ensure!(!input.source_key.trim().is_empty(), "candidate source key is required");
    if let Some(id) = tx
        .query_row(
            "SELECT candidate_id FROM candidate_origins WHERE source_key = ?1",
            [&input.source_key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok(CandidateIntakeOutcome::Merged(id));
    }
    let origin = query_task(tx, &input.work_item_id)?
        .filter(|task| task.deleted_at.is_none())
        .context("candidate origin must be a live task")?;
    anyhow::ensure!(
        query_product(tx, &origin.product_id)?.is_some_and(|product| product.status != "archived"),
        "candidate product must not be archived"
    );
    let root_id = chain_root(tx, &origin.id)?;
    let root = query_task(tx, &root_id)?.context("candidate chain root is missing")?;
    let mut own_chain = std::collections::HashSet::from([origin.id.clone(), root_id.clone()]);
    own_chain.extend(crate::chain_helpers::collect_chain_revision_ids_including_deleted(
        tx, &root_id,
    )?);
    let proposed = fingerprint(&input.name, Some(&input.description));
    if let Some(id) = crate::candidate_decisions::open_task_duplicate(
        tx,
        &origin.product_id,
        &input.name,
        &input.description,
        &own_chain,
    )? {
        return Ok(CandidateIntakeOutcome::DuplicateTask(id));
    }
    let mut candidates = tx.prepare(&format!(
        "{SELECT} WHERE product_id = ?1 AND closure_reason IS NULL AND (state IN ('unreviewed', 'kept')
         OR (state = 'rejected' AND CAST(rejected_at AS INTEGER) >= unixepoch() - 90 * 86400))
         ORDER BY CASE state WHEN 'rejected' THEN 1 ELSE 0 END, created_at, id"
    ))?;
    let rows = candidates.query_map([&origin.product_id], map_candidate)?;
    let mut matched = None;
    for row in rows {
        let candidate = row?;
        if proposed
            .duplicate_of(&fingerprint(&candidate.name, Some(&candidate.description)))
            .is_some()
        {
            if candidate.state == "rejected" {
                return Ok(CandidateIntakeOutcome::PreviouslyRejected(candidate.id));
            }
            matched = Some(candidate.id);
            break;
        }
    }
    let now = now_string();
    let id = matched.clone().unwrap_or_else(|| next_id("cand"));
    if matched.is_none() {
        let origin_project_id = crate::followup_placement::resolve_origin_project_in_tx(tx, &origin)?;
        tx.execute(
            "INSERT INTO candidate_tasks
             (id, product_id, project_id, name, description, rationale, effort, work_kind, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                id,
                origin.product_id,
                origin_project_id,
                input.name,
                input.description,
                input.rationale,
                input.effort,
                input.work_kind,
                now
            ],
        )?;
    }
    tx.execute(
        "INSERT INTO candidate_origins
         (candidate_id, source_key, work_item_id, chain_root_id, pr_url, rationale, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            input.source_key,
            origin.id,
            root_id,
            origin.pr_url.or(root.pr_url),
            input.rationale,
            now
        ],
    )?;
    Ok(if matched.is_some() {
        CandidateIntakeOutcome::Merged(id)
    } else {
        CandidateIntakeOutcome::Created(id)
    })
}

/// The task writer calls this inside its transaction, using the same matching
/// rules as intake. Automatic closures never become owner rejections.
pub(crate) fn close_candidates_for_task(
    conn: &Connection,
    task_id: &str,
    product_id: &str,
    name: &str,
    description: &str,
) -> Result<()> {
    let proposed = fingerprint(name, Some(description));
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE product_id = ?1 AND state IN ('unreviewed', 'kept') AND closure_reason IS NULL"
    ))?;
    let candidates = stmt
        .query_map([product_id], map_candidate)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for candidate in candidates {
        if proposed
            .duplicate_of(&fingerprint(&candidate.name, Some(&candidate.description)))
            .is_some()
        {
            conn.execute(
                "UPDATE candidate_tasks SET closure_reason = 'duplicate_task', duplicate_task_id = ?2,
                 updated_at = ?3 WHERE id = ?1",
                params![candidate.id, task_id, now_string()],
            )?;
            crate::deferred_scope_tracking::refresh_candidate_notices(conn, &candidate.id)?;
        }
    }
    Ok(())
}

/// Complete acceptance in the same transaction that creates the ordinary task.
///
/// When classified deferred-scope routing is on, candidates carrying a
/// `deferred-scope:` origin must pass background-reviewer triage
/// (`state = 'kept'`) before any task can be accepted for them, and
/// automatically receive `blocks` dependency edges onto any unfinished
/// deferral-origin chain root so kept deferred work still waits for its
/// originating PR chain to finish. When that kill switch is off, deferral
/// origins use the same unreviewed-or-kept acceptance as ordinary
/// follow-up candidates and do not grow origin-chain edges.
pub fn accept_candidate_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    candidate_id: &str,
    task_id: &str,
) -> Result<bool> {
    accept_candidate_in_transaction_with_classified_routing(
        tx,
        candidate_id,
        task_id,
        crate::deferred_scope_tracking::classified_routing_enabled(tx)?,
    )
}

/// [`accept_candidate_in_transaction`] with the classified-routing kill switch.
pub fn accept_candidate_in_transaction_with_classified_routing(
    tx: &rusqlite::Transaction<'_>,
    candidate_id: &str,
    task_id: &str,
    classified_routing: bool,
) -> Result<bool> {
    accept_candidate_in_transaction_inner(tx, candidate_id, task_id, classified_routing, classified_routing, false)
}

/// Owner acceptance inside the task-creation transaction: allows direct acceptance
/// of unreviewed `deferred-scope:` candidates while preserving origin-chain edges
/// when `classified_routing` is enabled, and records `owner_final = 1`.
pub(crate) fn accept_candidate_for_owner_in_transaction(
    tx: &rusqlite::Transaction<'_>,
    candidate_id: &str,
    task_id: &str,
    classified_routing: bool,
) -> Result<bool> {
    accept_candidate_in_transaction_inner(tx, candidate_id, task_id, classified_routing, false, true)
}

fn accept_candidate_in_transaction_inner(
    tx: &rusqlite::Transaction<'_>,
    candidate_id: &str,
    task_id: &str,
    classified_routing: bool,
    require_kept_for_deferral: bool,
    mark_owner_final: bool,
) -> Result<bool> {
    let now = now_string();
    let deferral_prefix = format!("{}%", crate::deferred_scope::DEFERRAL_CANDIDATE_SOURCE_PREFIX);
    let owner_final_sql = if mark_owner_final { ", owner_final = 1" } else { "" };
    let updated = if require_kept_for_deferral {
        tx.execute(
            &format!(
                "UPDATE candidate_tasks SET state = 'accepted', accepted_task_id = ?2,
                 closure_reason = NULL, duplicate_task_id = NULL, updated_at = ?3{owner_final_sql}
                 WHERE id = ?1
                 AND (
                     state = 'kept'
                     OR (
                         state = 'unreviewed'
                         AND NOT EXISTS (
                             SELECT 1 FROM candidate_origins o
                             WHERE o.candidate_id = candidate_tasks.id
                               AND o.source_key LIKE ?4
                         )
                     )
                 )
                 AND (closure_reason IS NULL OR (closure_reason = 'duplicate_task' AND duplicate_task_id = ?2))
                 AND EXISTS (SELECT 1 FROM tasks WHERE id = ?2
                             AND product_id = candidate_tasks.product_id AND deleted_at IS NULL)"
            ),
            params![candidate_id, task_id, now, deferral_prefix],
        )? > 0
    } else {
        tx.execute(
            &format!(
                "UPDATE candidate_tasks SET state = 'accepted', accepted_task_id = ?2,
                 closure_reason = NULL, duplicate_task_id = NULL, updated_at = ?3{owner_final_sql}
                 WHERE id = ?1
                 AND state IN ('unreviewed', 'kept')
                 AND (closure_reason IS NULL OR (closure_reason = 'duplicate_task' AND duplicate_task_id = ?2))
                 AND EXISTS (SELECT 1 FROM tasks WHERE id = ?2
                             AND product_id = candidate_tasks.product_id AND deleted_at IS NULL)"
            ),
            params![candidate_id, task_id, now],
        )? > 0
    };
    if !updated {
        return Ok(false);
    }
    crate::deferred_scope_tracking::refresh_candidate_notices(tx, candidate_id)?;
    if !classified_routing {
        return Ok(true);
    }
    let mut prereqs = std::collections::BTreeSet::new();
    for origin in candidate_origins_in_tx(tx, candidate_id)? {
        if crate::deferred_scope::is_deferral_candidate_source_key(&origin.source_key) {
            for root in crate::dep_helpers::unfinished_origin_dependency(tx, &origin.work_item_id)? {
                if root != task_id {
                    prereqs.insert(root);
                }
            }
        }
    }
    if !prereqs.is_empty() {
        let mut pending = crate::event_publish::PendingEvents::new();
        for prereq_id in prereqs {
            crate::dep_helpers::add_dependency_edge_in_tx_as_actor(
                &mut pending,
                tx,
                task_id,
                &prereq_id,
                crate::work_dependencies::RELATION_BLOCKS,
                &now,
                "engine",
            )?;
        }
    }
    Ok(true)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn intake_candidate(&self, input: &CandidateIntake) -> Result<CandidateIntakeOutcome> {
        self.intake_candidate_with_review(input, false, None)
    }

    /// Store a candidate and optionally enqueue reviewer intake atomically.
    pub fn intake_candidate_with_review(
        &self,
        input: &CandidateIntake,
        enqueue_review: bool,
        execution_id: Option<&str>,
    ) -> Result<CandidateIntakeOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = intake_candidate_in_transaction(&tx, input)?;
        if enqueue_review && let CandidateIntakeOutcome::Created(id) | CandidateIntakeOutcome::Merged(id) = &outcome {
            crate::candidate_review::enqueue_candidate_review_in_transaction(&tx, id, execution_id)?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    pub fn get_candidate(&self, id: &str) -> Result<Option<CandidateTask>> {
        Ok(self
            .connect()?
            .query_row(&format!("{SELECT} WHERE id = ?1"), [id], map_candidate)
            .optional()?)
    }

    pub fn list_candidates(&self, product_id: &str) -> Result<Vec<CandidateTask>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!("{SELECT} WHERE product_id = ?1 ORDER BY created_at, id"))?;
        Ok(stmt
            .query_map([product_id], map_candidate)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn candidate_origins(&self, id: &str) -> Result<Vec<CandidateOrigin>> {
        let conn = self.connect()?;
        candidate_origins_in_tx(&conn, id)
    }

    /// Storage operation for future review/owner routing; authorization belongs
    /// to that routing. Accepted candidates must use the task-creation transaction.
    pub fn review_candidate(&self, id: &str, keep: bool, reason: Option<&str>) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE candidate_tasks SET state = ?2, rejection_reason = ?3,
             rejected_at = CASE WHEN ?2 = 'rejected' THEN ?4 ELSE NULL END, updated_at = ?4
             WHERE id = ?1 AND state IN ('unreviewed', 'kept') AND closure_reason IS NULL",
            params![
                id,
                if keep { "kept" } else { "rejected" },
                if keep { None } else { reason },
                now_string()
            ],
        )? > 0;
        crate::deferred_scope_tracking::refresh_candidate_notices(&tx, id)?;
        tx.commit()?;
        Ok(updated)
    }
}

pub(crate) fn stage_proposal(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    proposal_id: &str,
    payload_json: &str,
    execution_id: &str,
    enqueue_review: bool,
) -> Result<crate::proposal_apply::ApplyDecision> {
    use crate::proposal_apply::{ApplyDecision, ApplyOutcome};
    let payload: boss_protocol::FollowupTaskProposalPayload = serde_json::from_str(payload_json)?;
    let input = CandidateIntake::builder()
        .source_key(proposal_id)
        .work_item_id(work_item_id)
        .name(payload.proposed_name)
        .description(payload.proposed_description)
        .rationale(payload.rationale)
        .maybe_effort(payload.proposed_effort.map(|effort| effort.as_str().to_owned()))
        .maybe_work_kind(payload.proposed_work_kind)
        .build();
    Ok(match intake_candidate_in_transaction(tx, &input)? {
        CandidateIntakeOutcome::Created(id) | CandidateIntakeOutcome::Merged(id) => {
            if enqueue_review {
                crate::candidate_review::enqueue_candidate_review_in_transaction(tx, &id, Some(execution_id))?;
            }
            ApplyDecision::Applied(ApplyOutcome {
                applied_ref: Some(id),
                decision_reason: Some("Stored as an unreviewed candidate; no task created".into()),
                ..Default::default()
            })
        }
        CandidateIntakeOutcome::DuplicateTask(id) => ApplyDecision::Rejected(format!("Duplicate of open task {id}")),
        CandidateIntakeOutcome::PreviouslyRejected(id) => {
            ApplyDecision::Rejected(format!("Previously declined candidate {id}"))
        }
    })
}
