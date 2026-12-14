//! Automatic repairs that end a request return an explanation to the PR card.

use crate::*;
use boss_protocol::{MergePopoverStatus, MergeRequestEndReason, MergeRequestEnded};

pub(crate) const MIGRATION_ID: &str = "20261214_2120_merge_request_ended";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE merge_request_endings (
            intent_id TEXT PRIMARY KEY REFERENCES merge_intents(id),
            explanation TEXT NOT NULL,
            comparison_attempted_at INTEGER
         );
         CREATE INDEX merge_repair_owner_questions ON merge_intent_review_attempts(intent_id, head_sha)
            WHERE error_class = 'owner_judgement_required';
         CREATE TRIGGER merge_repair_note_clear_on_head
         AFTER UPDATE OF pr_head_sha ON tasks
         WHEN NULLIF(TRIM(NEW.pr_head_sha), '') IS NOT NULL
         BEGIN
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.id AND status = 'needs_review' AND on_card = 1
              AND decided_head_sha != TRIM(NEW.pr_head_sha)
              AND id IN (SELECT intent_id FROM merge_request_endings);
         END;",
    )?;
    // Data recovery runs through the live kill switch, including questions
    // written while it was disabled. No irreversible flag-blind startup sweep.
    Ok(())
}

fn end_in_tx(
    conn: &Connection,
    pending: &mut PendingEvents,
    intent_id: &str,
    note: &MergeRequestEnded,
) -> Result<bool> {
    let Some(intent) = crate::merge_intent::query_intent(conn, "id = ?1 AND status = 'active'", [intent_id])? else {
        return Ok(false);
    };
    conn.execute(
        "INSERT INTO merge_request_endings(intent_id, explanation) VALUES (?1, ?2)
        ON CONFLICT(intent_id) DO UPDATE SET explanation = excluded.explanation",
        params![intent_id, serde_json::to_string(note)?],
    )?;
    // Retire the question and publish the child removal in this transaction.
    let retired = crate::merge_intent_decision::retire_decisions_for_item_in_tx(
        conn,
        Some(pending),
        &intent.work_item_id,
        None,
        "merge request ended; explanation returned to PR card",
    )?;
    for chore_id in retired {
        crate::attentions::lifecycle::dismiss_open_question_groups_for_task_in_tx(
            conn,
            &chore_id,
            crate::attentions::lifecycle::REASON_SOURCE_TASK_ARCHIVED,
            &now_string(),
        )?;
    }
    crate::merge_intent::end_by_id(
        conn,
        intent_id,
        &crate::MergeIntentEnd {
            status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
            reason: note.reason.code(),
            detail: Some(note.summary()),
            decided_head_sha: Some(note.repaired_head.clone()),
        },
    )?;
    // A stale legacy question is history, never a note for a different head.
    conn.execute(
        "UPDATE merge_intents SET on_card = 0 WHERE id = ?1 AND EXISTS (
        SELECT 1 FROM tasks WHERE id = merge_intents.work_item_id
          AND NULLIF(TRIM(pr_head_sha), '') IS NOT NULL AND TRIM(pr_head_sha) != ?2)",
        params![intent_id, note.repaired_head],
    )?;
    conn.execute(
        "UPDATE github_merge_intents SET status = 'disarm_pending'
        WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
        params![intent.work_item_id, intent.pr_url],
    )?;
    // Keep the submission tracked until the poller cancels it remotely.
    crate::trunk_merge_intents::mark_active_trunk_intent_withdraw_in_tx(conn, &intent.work_item_id)?;
    conn.execute(
        "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
        WHERE id = ?1 AND pr_url = ?2",
        params![intent.work_item_id, intent.pr_url],
    )?;
    crate::board_notifications::stage_task_board_change(pending, conn, &intent.work_item_id)?;
    Ok(true)
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn claim_merge_ending_comparison(
        &self,
        work_item_id: &str,
    ) -> Result<Option<(String, String, MergeRequestEnded)>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT i.id, i.pr_url, e.explanation
            FROM merge_intents i JOIN merge_request_endings e ON e.intent_id = i.id
            WHERE i.work_item_id = ?1 AND i.on_card = 1
              AND json_extract(e.explanation, '$.comparison') IS NULL
              AND (e.comparison_attempted_at IS NULL OR e.comparison_attempted_at <= unixepoch() - 600)",
                [work_item_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((id, _, _)) = &row {
            tx.execute(
                "UPDATE merge_request_endings SET comparison_attempted_at = unixepoch() WHERE intent_id = ?1",
                [id],
            )?;
        }
        tx.commit()?;
        row.map(|(id, pr, raw)| Ok((id, pr, serde_json::from_str(&raw)?)))
            .transpose()
    }

    pub fn record_merge_ending_comparison(
        &self,
        intent_id: &str,
        comparison: &boss_protocol::MergeRepairComparison,
    ) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<String> = tx
            .query_row(
                "SELECT work_item_id FROM merge_intents WHERE id = ?1 AND on_card = 1",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(owner) = owner else {
            return Ok(());
        };
        tx.execute(
            "UPDATE merge_request_endings SET explanation = json_set(explanation,
            '$.comparison', json(?2)) WHERE intent_id = ?1",
            params![intent_id, serde_json::to_string(comparison)?],
        )?;
        let mut pending = PendingEvents::new();
        crate::board_notifications::stage_task_board_change(&mut pending, &tx, &owner)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Reject a stale assessment without changing a newer request or head.
    pub fn end_merge_request_after_repair(&self, intent_id: &str, note: &MergeRequestEnded) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let applicable: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intents i JOIN tasks t
            ON t.id = i.work_item_id AND t.pr_url = i.pr_url
            WHERE i.id = ?1 AND i.status = 'active' AND i.approved_head_sha = ?2
              AND TRIM(t.pr_head_sha) = ?3 AND t.deleted_at IS NULL
              AND t.status IN ('in_review', 'blocked'))",
            params![intent_id, note.approved_head, note.repaired_head],
            |row| row.get(0),
        )?;
        if !applicable {
            return Ok(false);
        }
        let mut pending = PendingEvents::new();
        let ended = end_in_tx(&tx, &mut pending, intent_id, note)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(ended)
    }

    /// Idempotent upgrade of old, explicitly classified repair questions.
    /// The poller's live flag gates this on every pass, independent of CI.
    pub fn migrate_merge_repair_questions(&self) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut stmt = tx.prepare(
                "SELECT i.id, i.approved_head_sha, i.decided_head_sha,
                COALESCE(i.detail, '') || char(10) || COALESCE(r.detail, '') || char(10) ||
                COALESCE((SELECT t.description FROM tasks t WHERE t.created_via =
                    'merge_intent:decision:' || i.work_item_id || ':' || i.id || ':' || i.decided_head_sha LIMIT 1), '')
                FROM merge_intent_review_attempts r JOIN merge_intents i ON i.id = r.intent_id
                AND i.decided_head_sha = r.head_sha
                WHERE r.error_class = 'owner_judgement_required' AND i.status = 'active'
                AND i.reason = 'awaiting_owner_decision'",
            )?;
            collect_rows(stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?)?
        };
        let mut pending = PendingEvents::new();
        let mut count = 0;
        for (id, approved, head, detail) in rows {
            let note = legacy_explanation(approved.as_deref().unwrap_or(""), &head, &detail);
            count += usize::from(end_in_tx(&tx, &mut pending, &id, &note)?);
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(count)
    }
}

/// Only used for old rows whose schema stored prose instead of reason codes.
pub fn legacy_explanation(approved: &str, repaired: &str, detail: &str) -> MergeRequestEnded {
    let lower = detail
        .split('`')
        .step_by(2)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let reason = if lower.contains("appears to reverse an explicit owner decision") {
        MergeRequestEndReason::ReversedOwnerDecision
    } else if [
        "main snapshot",
        "main's comparison snapshot",
        "main’s comparison snapshot",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
    {
        MergeRequestEndReason::MissingMainSnapshot
    } else {
        MergeRequestEndReason::OutsideScope
    };
    let scope_line = detail.lines().find(|line| line.starts_with("Out-of-scope files:"));
    let source = scope_line.unwrap_or(detail);
    let mut files: std::collections::BTreeSet<_> = source
        .split('`')
        .enumerate()
        .filter(|(index, path)| {
            index % 2 == 1 && boss_protocol::is_valid_review_file(path) && (path.contains('/') || path.contains('.'))
        })
        .map(|(_, path)| path.to_owned())
        .collect();
    if files.is_empty()
        && let Some(review) = detail
            .lines()
            .find_map(|line| serde_json::from_str::<boss_protocol::MergeRepairReview>(line).ok())
    {
        files.extend(review.items.into_iter().map(|item| item.file));
    }
    let files = files.into_iter().collect();
    let cause = detail
        .lines()
        .find_map(|line| {
            line.strip_prefix("Review before merging: ")
                .filter(|line| !line.is_empty())
        })
        .unwrap_or("An automatic fix needs review before merging.");
    MergeRequestEnded::builder().reason(reason).files(files).approved_head(approved).repaired_head(repaired)
        .detail(format!("{cause}\n\nThe original merge request has ended. Review the automatic fix before requesting the merge again."))
        .build()
}

pub(crate) fn project(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) -> Result<()> {
    let ids: Vec<&str> = tasks
        .iter()
        .chain(chores.iter())
        .filter_map(|task| task.merge_intent.as_ref())
        .filter(|intent| intent.status == boss_protocol::MERGE_INTENT_NEEDS_REVIEW)
        .map(|intent| intent.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT intent_id, explanation FROM merge_request_endings
        WHERE intent_id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = collect_rows(stmt.query_map([serde_json::to_string(&ids)?], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?)?;
    let notes: std::collections::HashMap<_, _> = rows
        .into_iter()
        .map(|(id, raw)| serde_json::from_str::<MergeRequestEnded>(&raw).map(|note| (id, note)))
        .collect::<std::result::Result<_, _>>()?;
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        let Some(note) = task.merge_intent.as_ref().and_then(|intent| notes.get(&intent.id)) else {
            continue;
        };
        // Other live work keeps its own merge status; the note is restored once
        // the existing review readiness rules say this is the owner's turn.
        if task.status != boss_protocol::TaskStatus::InReview || task.has_in_progress_revision {
            continue;
        }
        let can_merge = task.merge_queue_state.is_none();
        task.merge_popover_status = Some(
            MergePopoverStatus::builder()
                .request_merge(can_merge)
                .ended_request(note.clone())
                .summary(note.summary())
                .detail(note.detail.clone())
                .tone("neutral")
                .next_actor("human")
                .next_step("Review the automatic fix, then request the merge again.")
                .action(if can_merge {
                    "request_merge"
                } else {
                    "open_pull_request"
                })
                .build(),
        );
    }
    Ok(())
}
