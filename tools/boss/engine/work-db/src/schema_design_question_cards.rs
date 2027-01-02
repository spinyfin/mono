//! Project design questions onto the design's card without parking it.
//!
//! Adds `design` to the operator-question kinds that survive a status
//! change out of `blocked` (so a design can stay in review while its
//! questions are open) and includes those cards in the open-question view
//! after worker, candidate-review, and origin-gap cards.
use crate::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20270102_1800_design_question_cards";

pub(crate) const BINDING_MIGRATION_ID: &str = "20270102_2100_design_card_member_binding";

pub(crate) fn migrate_binding(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "ALTER TABLE operator_questions ADD COLUMN attention_member_id TEXT REFERENCES attentions(id) ON DELETE SET NULL;
         CREATE INDEX operator_questions_attention_member ON operator_questions(attention_member_id);
         CREATE TRIGGER design_card_member_deleted BEFORE DELETE ON attentions
         BEGIN
           UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'attention_deleted'
           WHERE attention_member_id = OLD.id AND status = 'open' AND question_kind = 'design';
         END;
         CREATE TRIGGER design_card_member_settled AFTER UPDATE OF answer_state ON attentions
         WHEN NEW.answer_state != 'open'
         BEGIN
           UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'attention_settled'
           WHERE attention_member_id = NEW.id AND status = 'open' AND question_kind = 'design';
         END;
         CREATE TRIGGER design_card_group_settled AFTER UPDATE OF state ON attention_groups
         WHEN NEW.state IN ('actioned', 'dismissed')
         BEGIN
           UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'attention_group_settled'
           WHERE attention_member_id IN (SELECT id FROM attentions WHERE group_id = NEW.id)
             AND status = 'open' AND question_kind = 'design';
         END;
         CREATE TRIGGER design_card_task_closed AFTER UPDATE OF status, deleted_at ON tasks
         WHEN NEW.status IN ('done', 'archived') OR NEW.deleted_at IS NOT NULL
         BEGIN
           UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = 'design_closed'
           WHERE work_item_id = NEW.id AND status = 'open' AND question_kind = 'design';
         END;",
    )?;
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"DROP TRIGGER IF EXISTS operator_questions_task_override;
CREATE TRIGGER operator_questions_task_override
         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND (NEW.deleted_at IS NOT OLD.deleted_at
             OR NEW.status IS NOT OLD.status
             OR NEW.blocked_reason IS NOT OLD.blocked_reason)
         BEGIN
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = CASE
                 WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                 WHEN NEW.status != 'blocked' THEN 'status_edited'
                 ELSE 'reason_edited' END
             WHERE work_item_id = NEW.id
               AND status IN ('open', 'pending_gatekeeper')
               AND (COALESCE(question_kind, 'worker') NOT IN ('candidate_review', 'origin_gap', 'design'))
               AND (status = 'open'
                 OR NEW.deleted_at IS NOT NULL
                 OR COALESCE((SELECT actor FROM task_status_audit_context), 'engine') != 'engine')
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')
                       OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));
         END;

DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
CREATE TRIGGER gatekeeper_events_task_override
         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND (NEW.deleted_at IS NOT OLD.deleted_at
             OR NEW.status IS NOT OLD.status
             OR NEW.blocked_reason IS NOT OLD.blocked_reason)
         BEGIN
             UPDATE gatekeeper_events
             SET state = 'resolved',
                 disposition = 'superseded_by_operator',
                 resolved_at = strftime('%s', 'now')
             WHERE work_item_id = NEW.id
               AND state IN ('queued', 'evaluating')
               AND trigger_kind != 'unparkable_question'
               AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')
               AND (NEW.deleted_at IS NOT NULL
                 OR (1
                   AND COALESCE((SELECT actor FROM task_status_audit_context), 'engine') != 'engine'))
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));
         END;

DROP TRIGGER IF EXISTS gatekeeper_operator_edit;
CREATE TRIGGER gatekeeper_operator_edit
         AFTER UPDATE ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           INSERT OR IGNORE INTO gatekeeper_event_operator_edits (gatekeeper_event_id, work_item_id)
           SELECT id, NEW.id FROM gatekeeper_events WHERE state IN ('queued', 'evaluating');
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (1)
             AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')
             AND (
               work_item_id = NEW.id
               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.id)
             );
         END;

DROP VIEW open_operator_questions;
CREATE VIEW open_operator_questions AS
         WITH legacy AS (SELECT
        oq.work_item_id,
        json_patch(
            oq.question_json,
            json_object(
                'id', oq.id,
                'question_kind', COALESCE(oq.question_kind, 'worker'),
                'asked_at', oq.created_at,
                'execution_id', COALESCE(oq.execution_id, ''),
                'run_summary', (
                    SELECT json_extract(wp.payload_json, '$.summary')
                    FROM worker_proposals wp
                    WHERE wp.id = oq.proposal_id
                ),
                'provenance', CASE
                    WHEN oq.gatekeeper_event_id IS NULL THEN NULL
                    ELSE (
                        SELECT json_object(
                            'gatekeeper_event_id', ge.id,
                            'origin', CASE ge.disposition
                                WHEN 'forwarded' THEN 'rewritten'
                                WHEN 'raised_card' THEN 'raised_by_coordinator'
                                WHEN 'superseded_by_newer_event' THEN 'superseded_by_newer_event'
                                WHEN 'passthrough_unavailable' THEN 'passthrough_unavailable'
                                WHEN 'passthrough_timeout' THEN 'passthrough_timeout'
                                WHEN 'passthrough_loop_cap' THEN 'passthrough_loop_cap'
                                WHEN 'passthrough_rate_limit' THEN 'passthrough_rate_limit'
                                ELSE 'passthrough_unavailable'
                            END,
                            'decision_summary', ge.decision_summary,
                            'original_question', CASE
                                WHEN oq.original_question_json IS NULL THEN NULL
                                ELSE json_object(
                                    'text', COALESCE(json_extract(oq.original_question_json, '$.text'), ''),
                                    'explanation', COALESCE(json_extract(oq.original_question_json, '$.explanation'), ''),
                                    'run_summary', (
                                        SELECT json_extract(wp2.payload_json, '$.summary')
                                        FROM worker_proposals wp2
                                        WHERE wp2.id = oq.proposal_id
                                    )
                                )
                            END
                        )
                        FROM gatekeeper_events ge
                        WHERE ge.id = oq.gatekeeper_event_id
                    )
                END
            )
        ) AS view_json
    FROM operator_questions oq
    WHERE oq.status = 'open'
               AND oq.id = COALESCE((SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'worker'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'candidate_review'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'origin_gap'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'design')))
         SELECT legacy.work_item_id, json_patch(legacy.view_json, json_object(
             '_forward_resolution', json((SELECT json_extract(a.detail_json, '$.resolution')
                 FROM gatekeeper_actions a
                 WHERE a.gatekeeper_event_id = json_extract(legacy.view_json, '$.provenance.gatekeeper_event_id')
                   AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'
                 ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1))
         )) AS view_json FROM legacy;"#,
    )?;
    conn.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
    Ok(())
}
