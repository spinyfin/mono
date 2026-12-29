//! Durable revision-creation failure tracking, stuck-comment backfill
//! migration, and `comment_revision_uncreated` attention reconciliation.

use std::collections::BTreeSet;

use boss_engine_storage_values::attention_kinds::COMMENT_REVISION_UNCREATED_ATTENTION_KIND;

use super::*;
use crate::workitems::{insert_attention_item_row, upsert_refreshing_work_item_attention_in_tx};

pub(crate) const COMMENT_REVISION_FAILURES_MIGRATION_ID: &str = "20261229_0545_comment_revision_failures";

const STUCK_ORPHAN_REASON: &str =
    "Anchor was lost before a revision was created. Retry to create a revision using the original quote.";
const STUCK_UNCREATED_REASON: &str = "No revision was created for this comment. Retry to start one.";

/// Adds `revise_failed_at`, `revise_error`, and `revise_needs_attention` to
/// `work_comments`, then surfaces pre-existing comments that asked for a
/// revision with none created (`revise_task_id IS NULL`) as needing attention
/// without auto-starting old revisions.
pub(crate) fn migrate_comment_revision_failures(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "work_comments", "revise_failed_at")? {
        conn.execute_batch("ALTER TABLE work_comments ADD COLUMN revise_failed_at TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "work_comments", "revise_error")? {
        conn.execute_batch("ALTER TABLE work_comments ADD COLUMN revise_error TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "work_comments", "revise_needs_attention")? {
        conn.execute_batch("ALTER TABLE work_comments ADD COLUMN revise_needs_attention INTEGER NOT NULL DEFAULT 0")?;
    }
    flag_existing_stuck_revision_comments_on(conn)?;
    Ok(())
}

fn flag_existing_stuck_revision_comments_on(conn: &Connection) -> Result<()> {
    let sql = format!(
        "SELECT {COMMENT_COLUMNS} FROM work_comments
         WHERE intent = '{INTENT_REVISION}'
           AND revise_task_id IS NULL
           AND status IN ('{COMMENT_STATUS_ACTIVE}', '{COMMENT_STATUS_ORPHANED}')
         ORDER BY created_at ASC, id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let candidates = collect_rows(stmt.query_map([], map_comment)?)?;

    flag_stuck_candidates_on(conn, candidates, true)
}

fn flag_stuck_candidates_on(
    conn: &Connection,
    candidates: Vec<WorkComment>,
    include_active_non_guide: bool,
) -> Result<()> {
    let mut affected_artifacts = BTreeSet::new();
    for comment in candidates {
        // Active review-guide comments on a still-open PR intentionally wait
        // for the reviewer's batch "Revise PR" action rather than auto-starting
        // on classification. Orphaned guide comments (previously excluded from
        // `revisable_comment_predicate`) and comments on closed PRs are stuck.
        if comment.artifact_kind == "pr_review_guide"
            && comment.status == COMMENT_STATUS_ACTIVE
            && matches!(
                super::super::feedback_target::resolve_feedback_target_on(
                    conn,
                    &comment.artifact_kind,
                    &comment.artifact_id,
                )?,
                Some(
                    super::super::feedback_target::FeedbackTarget::PullRequestImplementation {
                        pr_lifecycle: DocOwnerPrLifecycle::Open,
                        ..
                    }
                )
            )
        {
            continue;
        }

        // When `auto_comment_revision` is disabled, active non-guide comments
        // are intentionally waiting for an explicit Revise click rather than
        // representing an interrupted automatic dispatch.
        if !include_active_non_guide && comment.status == COMMENT_STATUS_ACTIVE {
            continue;
        }

        let reason = if comment.status == COMMENT_STATUS_ORPHANED
            || comment.last_resolved_with.as_deref() == Some(RESOLVED_WITH_ORPHAN)
        {
            STUCK_ORPHAN_REASON
        } else {
            STUCK_UNCREATED_REASON
        };
        conn.execute(
            "UPDATE work_comments
             SET revise_needs_attention = 1,
                 revise_failed_at = COALESCE(revise_failed_at, intent_classified_at, updated_at),
                 revise_error = COALESCE(revise_error, ?2)
             WHERE id = ?1",
            params![comment.id, reason],
        )?;
        affected_artifacts.insert((comment.artifact_kind, comment.artifact_id));
    }

    for (artifact_kind, artifact_id) in affected_artifacts {
        reconcile_comment_revision_attention_for_artifact_on(conn, &artifact_kind, &artifact_id)?;
    }
    Ok(())
}

fn resolve_comment_attention_owner_on(
    conn: &Connection,
    artifact_kind: &str,
    artifact_id: &str,
) -> Result<Option<String>> {
    if let Some(target) = super::super::feedback_target::resolve_feedback_target_on(conn, artifact_kind, artifact_id)? {
        let owner_id = target.owner_task_id().to_owned();
        if product_id_for_work_item(conn, &owner_id).is_ok() {
            return Ok(Some(owner_id));
        }
    }
    if artifact_kind == "work_item" && product_id_for_work_item(conn, artifact_id).is_ok() {
        return Ok(Some(artifact_id.to_owned()));
    }
    Ok(None)
}

fn query_uncreated_revision_comments_on(
    conn: &Connection,
    artifact_kind: Option<&str>,
    artifact_id: Option<&str>,
) -> Result<Vec<WorkComment>> {
    let mut sql = format!(
        "SELECT {COMMENT_COLUMNS} FROM work_comments
         WHERE status IN ('{COMMENT_STATUS_ACTIVE}', '{COMMENT_STATUS_ORPHANED}')
           AND intent = '{INTENT_REVISION}'
           AND revise_task_id IS NULL
           AND (revise_needs_attention != 0 OR revise_error IS NOT NULL)"
    );
    match (artifact_kind, artifact_id) {
        (Some(kind), Some(id)) => {
            sql.push_str(" AND artifact_kind = ?1 AND artifact_id = ?2 ORDER BY created_at ASC, id ASC");
            let mut stmt = conn.prepare(&sql)?;
            collect_rows(stmt.query_map(params![kind, id], map_comment)?)
        }
        _ => {
            sql.push_str(" ORDER BY created_at ASC, id ASC");
            let mut stmt = conn.prepare(&sql)?;
            collect_rows(stmt.query_map([], map_comment)?)
        }
    }
}

fn format_attention_summary(comments: &[WorkComment]) -> (String, String) {
    let count = comments.len();
    let title = if count == 1 {
        "1 comment asked for a revision with none created".to_owned()
    } else {
        format!("{count} comments asked for revisions with none created")
    };
    let mut body = String::from(
        "The following comment(s) requested a revision, but no revision was created. \
         Open the document's comment panel to retry or dismiss each comment (old revisions are not started automatically):\n",
    );
    for c in comments {
        let quote: String = c.anchor.exact.chars().take(120).collect();
        let comment_text: String = c.body.chars().take(160).collect();
        let reason = c.revise_error.as_deref().unwrap_or(STUCK_UNCREATED_REASON);
        body.push_str(&format!(
            "\n- `{}` (`{}`): \"{}\" — *{}* ({})",
            c.id, c.artifact_id, quote, comment_text, reason
        ));
    }
    (title, body)
}

fn upsert_comment_scoped_attention_on(conn: &Connection, comment: &WorkComment) -> Result<()> {
    let (title, body_markdown) = format_attention_summary(std::slice::from_ref(comment));
    if let Some(attn_id) =
        reraise_open_work_item_attention(conn, &comment.id, COMMENT_REVISION_UNCREATED_ATTENTION_KIND)?
    {
        conn.execute(
            "UPDATE work_attention_items SET title = ?2, body_markdown = ?3 WHERE id = ?1",
            params![attn_id, title, body_markdown],
        )?;
    } else {
        insert_attention_item_row(
            conn,
            &CreateAttentionItemInput {
                execution_id: None,
                work_item_id: Some(comment.id.clone()),
                kind: COMMENT_REVISION_UNCREATED_ATTENTION_KIND.to_owned(),
                status: Some("open".to_owned()),
                title,
                body_markdown,
                resolved_at: None,
            },
        )?;
    }
    Ok(())
}

/// Reconcile `comment_revision_uncreated` attention rows after any state
/// change affecting comments on `(artifact_kind, artifact_id)`.
pub(crate) fn reconcile_comment_revision_attention_for_artifact_on(
    conn: &Connection,
    artifact_kind: &str,
    artifact_id: &str,
) -> Result<()> {
    let artifact_stuck = query_uncreated_revision_comments_on(conn, Some(artifact_kind), Some(artifact_id))?;
    let stuck_ids: BTreeSet<&str> = artifact_stuck.iter().map(|c| c.id.as_str()).collect();
    let owner_task_id = resolve_comment_attention_owner_on(conn, artifact_kind, artifact_id)?;

    // Resolve any comment-scoped attention items on this artifact that are
    // either no longer stuck or are now owned by a real work item.
    let mut all_ids_stmt =
        conn.prepare("SELECT id FROM work_comments WHERE artifact_kind = ?1 AND artifact_id = ?2")?;
    let all_comment_ids: Vec<String> =
        collect_rows(all_ids_stmt.query_map(params![artifact_kind, artifact_id], |row| row.get(0))?)?;
    for cid in &all_comment_ids {
        if owner_task_id.is_some() || !stuck_ids.contains(cid.as_str()) {
            resolve_attention_kind_in_tx(conn, cid, COMMENT_REVISION_UNCREATED_ATTENTION_KIND)?;
        }
    }

    match owner_task_id {
        Some(owner_id) => {
            let mut owner_stuck = Vec::new();
            for comment in query_uncreated_revision_comments_on(conn, None, None)? {
                if resolve_comment_attention_owner_on(conn, &comment.artifact_kind, &comment.artifact_id)?.as_deref()
                    == Some(owner_id.as_str())
                {
                    owner_stuck.push(comment);
                }
            }
            if owner_stuck.is_empty() {
                resolve_attention_kind_in_tx(conn, &owner_id, COMMENT_REVISION_UNCREATED_ATTENTION_KIND)?;
            } else {
                let (title, body_markdown) = format_attention_summary(&owner_stuck);
                upsert_refreshing_work_item_attention_in_tx(
                    conn,
                    &owner_id,
                    COMMENT_REVISION_UNCREATED_ATTENTION_KIND,
                    &title,
                    &body_markdown,
                )?;
            }
        }
        None => {
            for comment in &artifact_stuck {
                upsert_comment_scoped_attention_on(conn, comment)?;
            }
        }
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record that creating a revision for `comment_ids` (or all revisable
    /// candidates on `(artifact_kind, artifact_id)` when `None`) failed with
    /// `error`, and file/refresh `comment_revision_uncreated` attention.
    pub fn record_comment_revise_failed(
        &self,
        artifact_kind: &str,
        artifact_id: &str,
        comment_ids: Option<&[String]>,
        error: &str,
    ) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidates = super::query_revisable_comments(&tx, artifact_kind, artifact_id, comment_ids)?;
        let now = now_string();
        let mut updated = Vec::with_capacity(candidates.len());
        for candidate in &candidates {
            let n = tx.execute(
                "UPDATE work_comments
                 SET revise_failed_at = ?2,
                     revise_error = ?3,
                     updated_at = ?2
                 WHERE id = ?1
                   AND revise_task_id IS NULL
                   AND intent = 'revision'
                   AND status IN ('active', 'orphaned')",
                params![candidate.id, now, error],
            )?;
            if n > 0 {
                updated.push(candidate.id.clone());
            }
        }
        reconcile_comment_revision_attention_for_artifact_on(&tx, artifact_kind, artifact_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// At engine startup, mark any revision-classified comments that have no
    /// task and no recorded failure as needing attention without starting them.
    /// When `auto_revise_enabled` is false, active comments are left waiting
    /// for an explicit Revise click instead of being flagged as interrupted.
    pub fn flag_interrupted_revision_comments_on_startup(&self, auto_revise_enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let sql = format!(
            "SELECT {COMMENT_COLUMNS} FROM work_comments
             WHERE intent = '{INTENT_REVISION}'
               AND revise_task_id IS NULL
               AND revise_error IS NULL
               AND revise_needs_attention = 0
               AND reopened_at IS NULL
               AND status IN ('{COMMENT_STATUS_ACTIVE}', '{COMMENT_STATUS_ORPHANED}')
             ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = tx.prepare(&sql)?;
        let candidates = collect_rows(stmt.query_map([], map_comment)?)?;
        drop(stmt);
        flag_stuck_candidates_on(&tx, candidates, auto_revise_enabled)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::revise_doc::tests::{make_comment, open_checker, seed_design_owned_artifact};
    use boss_protocol::{NavigatorSection, WorkItemPatch};
    use std::path::PathBuf;

    fn mem_db() -> WorkDb {
        crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
    }

    #[test]
    fn migration_surfaces_stuck_revision_comments_as_needing_attention_without_starting_revisions() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/5683".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        // Reproduce the incident comment: classified `revision`, orphaned 2s
        // later, no revision ever created.
        let stuck_orphan = make_comment(&db, &artifact_id, "  3.   2. Unix-socket daemon placement first");
        db.set_comment_intent(&stuck_orphan.id, "revision", 0.8).unwrap();
        db.set_comment_status(&stuck_orphan.id, "orphaned", Some("engine"))
            .unwrap();

        // An active `pr_doc` comment asking for a revision that also never had
        // a revision created.
        let stuck_active = make_comment(&db, &artifact_id, "Decision S2");
        db.set_comment_intent(&stuck_active.id, "revision", 0.9).unwrap();

        // A question comment must not be flagged as a stuck revision.
        let question = make_comment(&db, &artifact_id, "Why S2?");
        db.set_comment_intent(&question.id, "question", 0.9).unwrap();

        let tasks_before = db.list_tasks(&design.product_id, None, None, true).unwrap().len();

        // Re-run the migration step against these pre-existing rows.
        {
            let mut conn = db.connect().unwrap();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            migrate_comment_revision_failures(&tx).unwrap();
            tx.commit().unwrap();
        }

        // Old revisions MUST NOT be started automatically.
        let tasks_after = db.list_tasks(&design.product_id, None, None, true).unwrap().len();
        assert_eq!(
            tasks_after, tasks_before,
            "migration must not start old revisions automatically"
        );

        let orphan_after = db.get_comment(&stuck_orphan.id).unwrap().unwrap();
        assert!(orphan_after.revise_needs_attention);
        assert!(orphan_after.revise_failed_at.is_some());
        assert!(
            orphan_after
                .revise_error
                .as_deref()
                .unwrap_or_default()
                .contains("Anchor was lost"),
            "got {:?}",
            orphan_after.revise_error
        );
        assert!(orphan_after.revise_task_id.is_none());

        let active_after = db.get_comment(&stuck_active.id).unwrap().unwrap();
        assert!(active_after.revise_needs_attention);
        assert!(active_after.revise_error.is_some());

        let question_after = db.get_comment(&question.id).unwrap().unwrap();
        assert!(!question_after.revise_needs_attention);
        assert!(question_after.revise_error.is_none());

        // Owning design task has an open `comment_revision_uncreated` attention
        // item AND surfaces in Navigator `NeedsAttention`.
        let attentions = db.list_attention_items_for_work_item(&design.id).unwrap();
        assert!(
            attentions
                .iter()
                .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open"),
            "expected open comment_revision_uncreated attention on design task, got {attentions:?}"
        );

        let tree = db.get_work_tree(&design.product_id).unwrap();
        let projected_design = tree
            .tasks
            .iter()
            .chain(&tree.chores)
            .find(|t| t.id == design.id)
            .expect("design task in work tree");
        let nav_root = projected_design
            .navigator
            .as_ref()
            .and_then(|n| n.root.as_ref())
            .expect("navigator root projection");
        assert_eq!(nav_root.section, NavigatorSection::NeedsAttention);
        assert_eq!(nav_root.reason_label, "Comment revision needed");

        // Explicit per-comment retry on `stuck_orphan` claims ONLY that comment
        // (keeping the attention open for `stuck_active`); dismissing
        // `stuck_active` clears the last uncreated comment and resolves the
        // attention item.
        let retry_outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .comment_ids(vec![stuck_orphan.id.clone()])
                    .build(),
                &open_checker(),
            )
            .unwrap();
        assert!(matches!(retry_outcome, ReviseDocOutcome::Created { .. }));

        let retried = db.get_comment(&stuck_orphan.id).unwrap().unwrap();
        assert_eq!(retried.status, "in_revision");
        assert!(!retried.revise_needs_attention);
        assert!(retried.revise_error.is_none());
        assert!(retried.revise_failed_at.is_none());

        // Still open while `stuck_active` remains unaddressed.
        assert!(
            db.list_attention_items_for_work_item(&design.id)
                .unwrap()
                .iter()
                .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open")
        );

        // Dismissing the remaining stuck comment resolves the attention item.
        db.dismiss_comment(&stuck_active.id, Some("user:reviewer")).unwrap();
        assert!(
            !db.list_attention_items_for_work_item(&design.id)
                .unwrap()
                .iter()
                .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open"),
            "attention must resolve once no stuck/failed revision comments remain"
        );
    }

    #[test]
    fn startup_sweep_leaves_reopened_comments_untouched() {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/o/r/pull/5738".to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();

        let comment = make_comment(&db, &artifact_id, "Decision S2");
        db.set_comment_intent(&comment.id, "revision", 0.9).unwrap();

        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .comment_ids(vec![comment.id.clone()])
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let task_id = match outcome {
            ReviseDocOutcome::Created { task_id, .. } => task_id,
            other => panic!("expected Created, got {other:?}"),
        };

        // Reopen the comment via task abandonment (which clears revise_task_id
        // and stamps reopened_at).
        {
            let mut conn = db.connect().unwrap();
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let now = now_string();
            reconcile_comments_for_task(
                &tx,
                &task_id,
                CommentReconcileOutcome::Reopened {
                    include_resolved: false,
                },
                &now,
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let reopened = db.get_comment(&comment.id).unwrap().unwrap();
        assert_eq!(reopened.status, COMMENT_STATUS_ACTIVE);
        assert!(reopened.revise_task_id.is_none());
        assert!(reopened.reopened_at.is_some());
        assert!(!reopened.revise_needs_attention);
        assert!(reopened.revise_error.is_none());

        // Engine restart with auto-revise enabled must NOT overwrite a reopened
        // comment with "No revision was created" needs-attention state.
        db.flag_interrupted_revision_comments_on_startup(true).unwrap();

        let after = db.get_comment(&comment.id).unwrap().unwrap();
        assert_eq!(after.status, COMMENT_STATUS_ACTIVE);
        assert!(after.revise_task_id.is_none());
        assert!(after.reopened_at.is_some());
        assert!(!after.revise_needs_attention);
        assert!(after.revise_error.is_none());
        assert!(after.revise_failed_at.is_none());
        assert!(
            !db.list_attention_items_for_work_item(&design.id)
                .unwrap()
                .iter()
                .any(|a| a.kind == COMMENT_REVISION_UNCREATED_ATTENTION_KIND && a.status == "open"),
            "reopened comment must not raise comment_revision_uncreated attention on startup"
        );
    }
}
