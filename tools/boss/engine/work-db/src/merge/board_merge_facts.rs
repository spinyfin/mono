//! Read-only merge facts and chain-root lookup for phone `BoardService`
//! projection and `MergeWhenReady`.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{ItemKind, WorkDb, chain_helpers, classify_id, merge_evidence, query_task};

/// Per-product merge facts loaded in one read transaction for phone
/// `NavigatorCard.merge` projection.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct BoardMergeFacts {
    #[builder(default)]
    pub preparations: HashMap<String, crate::MergePreparation>,
    #[builder(default)]
    pub open_revisions: HashMap<String, Vec<boss_protocol::OpenMergeRevision>>,
    #[builder(default)]
    pub retry_conflict_revisions: HashMap<String, String>,
    #[builder(default = true)]
    pub auto_pr_maintenance_enabled: bool,
    pub merge_mechanism: Option<String>,
    #[builder(default)]
    pub pr_head_shas: HashMap<String, String>,
    #[builder(default)]
    pub withdrawing_trunk_roots: HashSet<String>,
    #[builder(default)]
    pub mismatched_trunk_pr_roots: HashSet<String>,
}

impl Default for BoardMergeFacts {
    fn default() -> Self {
        Self {
            preparations: HashMap::new(),
            open_revisions: HashMap::new(),
            retry_conflict_revisions: HashMap::new(),
            auto_pr_maintenance_enabled: true,
            merge_mechanism: None,
            pr_head_shas: HashMap::new(),
            withdrawing_trunk_roots: HashSet::new(),
            mismatched_trunk_pr_roots: HashSet::new(),
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The failed conflict revision a fresh merge press retries instead of confirming past.
    pub fn parked_conflict_revision_to_retry(&self, work_item_id: &str) -> Result<Option<String>> {
        parked_conflict_revision_on(&*self.connect()?, work_item_id)
    }

    /// Whether `work_item_id`'s bound `pr_url` has already been recorded as
    /// merged (`pr_merge_evidence`, `merge_intents.status = 'merged'`,
    /// `tasks.merge_queue_state = 'merged'`, or an active Trunk submission
    /// already marked `merged`).
    pub fn is_work_item_pr_merged(&self, work_item_id: &str, pr_url: &str) -> Result<bool> {
        let pr_url = pr_url.trim();
        if pr_url.is_empty() {
            return Ok(false);
        }
        let conn = self.connect()?;
        if crate::schema_init::table_exists(&conn, "pr_merge_evidence")? {
            let mut stmt = conn.prepare("SELECT canonical_pr_url FROM pr_merge_evidence WHERE root_task_id = ?1")?;
            let urls = stmt.query_map([work_item_id], |row| row.get::<_, String>(0))?;
            for row in urls {
                if merge_evidence::same_binding(&row?, pr_url) {
                    return Ok(true);
                }
            }
        }
        let queue_merged: bool = conn
            .query_row(
                "SELECT COALESCE(merge_queue_state, '') = 'merged' FROM tasks WHERE id = ?1",
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if queue_merged {
            return Ok(true);
        }
        if crate::schema_init::table_exists(&conn, "merge_intents")? {
            let intent_merged: bool = conn.query_row(
                "SELECT EXISTS(
                         SELECT 1 FROM merge_intents
                          WHERE work_item_id = ?1
                            AND pr_url = ?2
                            AND status = 'merged'
                     )",
                params![work_item_id, pr_url],
                |row| row.get(0),
            )?;
            if intent_merged {
                return Ok(true);
            }
        }
        if crate::schema_init::table_exists(&conn, "trunk_merge_intents")? {
            let trunk_merged: bool = conn.query_row(
                "SELECT EXISTS(
                         SELECT 1 FROM trunk_merge_intents
                          WHERE work_item_id = ?1
                            AND pr_url = ?2
                            AND (status = 'merged' OR (status = 'active' AND last_trunk_state = 'merged'))
                     )",
                params![work_item_id, pr_url],
                |row| row.get(0),
            )?;
            if trunk_merged {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Resolve a task, chore, or revision id to its owning chain root task id.
    ///
    /// Returns `Ok(None)` when `work_item_id` is not a task/chore/revision id
    /// or when either the row itself or its resolved root is missing.
    pub fn resolve_task_chain_root(&self, work_item_id: &str) -> Result<Option<String>> {
        let Ok(ItemKind::Task) = classify_id(work_item_id) else {
            return Ok(None);
        };
        let conn = self.connect()?;
        let Some(task) = query_task(&conn, work_item_id)? else {
            return Ok(None);
        };
        if task.deleted_at.is_some() {
            return Ok(None);
        }
        let root_id = chain_helpers::chain_root(&conn, work_item_id)?;
        if root_id != work_item_id {
            let Some(root_task) = query_task(&conn, &root_id)? else {
                return Ok(None);
            };
            if root_task.deleted_at.is_some() {
                return Ok(None);
            }
        }
        Ok(Some(root_id))
    }

    /// Batch-load per-product merge facts not carried on [`boss_protocol::Task`]
    /// (`auto_pr_maintenance_enabled`, product `merge_mechanism`, and observed
    /// `tasks.pr_head_sha` per root id) in one read transaction.
    pub fn load_board_merge_facts(&self, product_id: &str, root_ids: &[String]) -> Result<BoardMergeFacts> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let (auto_pr_maintenance_enabled, merge_mechanism): (bool, Option<String>) = tx
            .query_row(
                "SELECT COALESCE(auto_pr_maintenance_enabled, 1) != 0, merge_mechanism FROM products WHERE id = ?1",
                [product_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((true, None));
        let mut pr_head_shas = HashMap::new();
        let mut eligible_roots = Vec::new();
        let mut withdrawing_trunk_roots = HashSet::new();
        let mut mismatched_trunk_pr_roots = HashSet::new();
        if !root_ids.is_empty() {
            let ids_json = serde_json::to_string(root_ids)?;
            let mut stmt = tx.prepare(
                "SELECT id, TRIM(COALESCE(pr_head_sha, '')), NULLIF(TRIM(COALESCE(pr_url, '')), ''), status, archived_at
                 FROM tasks
                 WHERE id IN (SELECT value FROM json_each(?1))
                   AND deleted_at IS NULL",
            )?;
            let rows = stmt.query_map([&ids_json], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?;
            for row in rows {
                let (id, sha, pr_url, status, archived_at) = row?;
                if !sha.is_empty() {
                    pr_head_shas.insert(id.clone(), sha);
                }
                let is_terminal = status
                    .parse::<boss_protocol::TaskStatus>()
                    .is_ok_and(|s| s.is_terminal());
                if pr_url.is_some() && archived_at.is_none() && !is_terminal {
                    eligible_roots.push(id);
                }
            }
            if crate::schema_init::table_exists(&tx, "trunk_merge_intents")? {
                let mut trunk_stmt = tx.prepare(
                    "SELECT i.work_item_id, i.pr_url, i.last_trunk_state, COALESCE(t.pr_url, '')
                     FROM trunk_merge_intents i
                     JOIN tasks t ON t.id = i.work_item_id
                     WHERE i.status = 'active'
                       AND i.work_item_id IN (SELECT value FROM json_each(?1))",
                )?;
                let trunk_rows = trunk_stmt.query_map([&ids_json], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                for row in trunk_rows {
                    let (id, intent_pr, last_state, task_pr) = row?;
                    if !task_pr.is_empty() && intent_pr != task_pr {
                        mismatched_trunk_pr_roots.insert(id);
                    } else if last_state.as_deref() == Some(crate::TRUNK_INTENT_WITHDRAW) {
                        withdrawing_trunk_roots.insert(id);
                    }
                }
            }
        }
        let mut open_revisions = HashMap::new();
        let mut retry_conflict_revisions = HashMap::new();
        for root in &eligible_roots {
            open_revisions.insert(
                root.clone(),
                crate::review_guide_findings::open_merge_revisions_on(&tx, root)?,
            );
            if let Some(revision) = parked_conflict_revision_on(&tx, root)? {
                retry_conflict_revisions.insert(root.clone(), revision);
            }
        }
        let preparations = crate::merge_preparation::load_on(&tx, root_ids)?;
        Ok(BoardMergeFacts {
            preparations,
            open_revisions,
            retry_conflict_revisions,
            auto_pr_maintenance_enabled,
            merge_mechanism,
            pr_head_shas,
            withdrawing_trunk_roots,
            mismatched_trunk_pr_roots,
        })
    }
}

fn parked_conflict_revision_on(conn: &rusqlite::Connection, work_item_id: &str) -> Result<Option<String>> {
    let Some(latest) = crate::conflict_stop::latest_actionable_conflict_resolution_on(conn, work_item_id)? else {
        return Ok(None);
    };
    if !matches!(latest.status.as_str(), "failed" | "abandoned") {
        return Ok(None);
    }
    let Some(revision_id) = latest.revision_task_id else {
        return Ok(None);
    };
    let Some(task) = query_task(conn, &revision_id)? else {
        return Ok(None);
    };
    Ok((task.kind == boss_protocol::TaskKind::Revision
        && task
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX)
        && task.status.can_still_change_pr()
        && task.deleted_at.is_none()
        && task.archived_at.is_none()
        && task.archived_by.is_none())
    .then_some(revision_id))
}
