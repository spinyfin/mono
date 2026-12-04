//! Independent UTC migration for the background coordinator gatekeeper:
//! `gatekeeper_events`, `gatekeeper_actions`, widened `operator_questions`
//! (`pending_gatekeeper` status, nullable `execution_id`/`proposal_id`,
//! `original_question_json`, `gatekeeper_event_id`, `complete_item_on_yes`),
//! updated `open_operator_questions` view with optional provenance, and
//! `operator_questions_task_override` / `gatekeeper_events_task_override`
//! triggers.

use anyhow::Result;
use rusqlite::Connection;

use crate::schema_init::{table_exists, table_has_column};

pub(super) const MIGRATION_ID: &str = "20261203_2105_background_coordinator_gatekeeper";

const GATEKEEPER_TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS gatekeeper_events (
    id                       TEXT PRIMARY KEY,
    work_item_id             TEXT NOT NULL,
    product_id               TEXT NOT NULL,
    execution_id             TEXT NOT NULL,
    proposal_id              TEXT,
    operator_question_id     TEXT,
    trigger_kind             TEXT NOT NULL,
    original_payload_json    TEXT NOT NULL,
    task_snapshot_updated_at TEXT NOT NULL,
    task_description_sha256  TEXT NOT NULL,
    state                    TEXT NOT NULL CHECK (state IN ('queued', 'evaluating', 'resolved', 'passthrough')),
    disposition              TEXT,
    decision_summary         TEXT,
    result_question_id       TEXT,
    coordinator_spawn_token  TEXT,
    created_at               TEXT NOT NULL,
    started_at               TEXT,
    resolved_at              TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS gatekeeper_events_one_active_per_item
    ON gatekeeper_events(work_item_id) WHERE state IN ('queued', 'evaluating');
CREATE INDEX IF NOT EXISTS gatekeeper_events_by_product_time
    ON gatekeeper_events(product_id, created_at DESC);

CREATE TABLE IF NOT EXISTS gatekeeper_actions (
    id                  TEXT PRIMARY KEY,
    gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),
    action_kind         TEXT NOT NULL,
    target_id           TEXT NOT NULL,
    detail_json         TEXT NOT NULL,
    created_at          TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS gatekeeper_actions_by_event
    ON gatekeeper_actions(gatekeeper_event_id, created_at);
";

const OPEN_OPERATOR_QUESTIONS_VIEW_SQL: &str = "
DROP VIEW IF EXISTS open_operator_questions;
CREATE VIEW open_operator_questions AS
    SELECT
        oq.work_item_id,
        json_patch(
            oq.question_json,
            json_object(
                'id', oq.id,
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
    WHERE oq.status = 'open';
";

const TASK_OVERRIDE_TRIGGERS_SQL: &str = "
DROP TRIGGER IF EXISTS operator_questions_task_override;
CREATE TRIGGER operator_questions_task_override
AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
WHEN NEW.deleted_at IS NOT OLD.deleted_at
  OR NEW.status IS NOT OLD.status
  OR NEW.blocked_reason IS NOT OLD.blocked_reason
BEGIN
    UPDATE operator_questions
    SET status = 'withdrawn', withdrawn_reason = CASE
        WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
        WHEN NEW.status != 'blocked' THEN 'status_edited'
        ELSE 'reason_edited' END
    WHERE work_item_id = NEW.id
      AND status IN ('open', 'pending_gatekeeper')
      AND (NEW.deleted_at IS NOT NULL
        OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
        OR (NEW.blocked_reason IS NOT OLD.blocked_reason
            AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')
              OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));
END;

DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
CREATE TRIGGER gatekeeper_events_task_override
AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
WHEN NEW.deleted_at IS NOT OLD.deleted_at
  OR NEW.status IS NOT OLD.status
  OR NEW.blocked_reason IS NOT OLD.blocked_reason
BEGIN
    UPDATE gatekeeper_events
    SET state = 'resolved',
        disposition = 'superseded_by_operator',
        resolved_at = strftime('%s', 'now')
    WHERE work_item_id = NEW.id
      AND state IN ('queued', 'evaluating')
      AND (NEW.deleted_at IS NOT NULL
        OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
        OR (NEW.blocked_reason IS NOT OLD.blocked_reason
            AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));
END;
";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(GATEKEEPER_TABLES_SQL)?;

    if !table_has_column(conn, "operator_questions", "gatekeeper_event_id")? {
        rebuild_operator_questions(conn)?;
    }

    conn.execute_batch(OPEN_OPERATOR_QUESTIONS_VIEW_SQL)?;
    conn.execute_batch(TASK_OVERRIDE_TRIGGERS_SQL)?;
    Ok(())
}

fn rebuild_operator_questions(conn: &Connection) -> Result<()> {
    let has_stuck = table_has_column(conn, "operator_questions", "stuck_classification")?;
    let has_conflict = table_has_column(conn, "operator_questions", "conflict_resolution_id")?;
    let has_dismissal = table_has_column(conn, "operator_questions", "dismissal_json")?;
    let has_supersede = table_has_column(conn, "operator_questions", "supersede_close_json")?;
    let has_board_changes = table_exists(conn, "board_changes")?;
    let has_question_links = table_exists(conn, "operator_question_links")?;
    let has_promotion_notifications = table_exists(conn, "question_promotion_notifications")?;

    // `operator_question_links` holds a FOREIGN KEY referencing
    // `operator_questions(id)` and this migration runs inside `BEGIN IMMEDIATE`
    // with `PRAGMA foreign_keys = ON`. Stash link rows in a temp table and
    // restore them after swapping `operator_questions` so `DROP TABLE` never
    // violates foreign keys and all links survive atomically.
    if has_question_links {
        conn.execute_batch(
            "CREATE TEMP TABLE _gatekeeper_migr_oq_links AS SELECT * FROM operator_question_links;
             DELETE FROM operator_question_links;",
        )?;
    }

    conn.execute_batch(
        "CREATE TABLE operator_questions_new (
            id TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            execution_id TEXT,
            proposal_id TEXT,
            question_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending_gatekeeper', 'open', 'answered', 'withdrawn')),
            answer_json TEXT,
            answered_by TEXT,
            answered_at TEXT,
            withdrawn_reason TEXT,
            created_at TEXT NOT NULL,
            stuck_classification TEXT NOT NULL DEFAULT 'unknown_legacy',
            conflict_resolution_id TEXT,
            dismissal_json TEXT,
            supersede_close_json TEXT,
            original_question_json TEXT,
            gatekeeper_event_id TEXT REFERENCES gatekeeper_events(id),
            complete_item_on_yes INTEGER NOT NULL DEFAULT 0
        );",
    )?;

    let stuck_expr = if has_stuck {
        "stuck_classification"
    } else {
        "'unknown_legacy'"
    };
    let conflict_expr = if has_conflict { "conflict_resolution_id" } else { "NULL" };
    let dismissal_expr = if has_dismissal { "dismissal_json" } else { "NULL" };
    let supersede_expr = if has_supersede { "supersede_close_json" } else { "NULL" };

    // SQLite re-parses every view and trigger on `ALTER TABLE ... RENAME`, so
    // drop views and triggers referencing `operator_questions` before swapping
    // the table; `migrate` recreates them immediately after this function.
    conn.execute_batch(
        "DROP VIEW IF EXISTS open_operator_questions;
         DROP TRIGGER IF EXISTS operator_questions_task_override;
         DROP TRIGGER IF EXISTS gatekeeper_events_task_override;",
    )?;

    conn.execute_batch(&format!(
        "INSERT INTO operator_questions_new (
            id, work_item_id, execution_id, proposal_id, question_json, status,
            answer_json, answered_by, answered_at, withdrawn_reason, created_at,
            stuck_classification, conflict_resolution_id, dismissal_json,
            supersede_close_json, original_question_json, gatekeeper_event_id,
            complete_item_on_yes
         )
         SELECT
            id, work_item_id, execution_id, proposal_id, question_json, status,
            answer_json, answered_by, answered_at, withdrawn_reason, created_at,
            {stuck_expr}, {conflict_expr}, {dismissal_expr},
            {supersede_expr}, question_json, NULL, 0
         FROM operator_questions;
         DROP TABLE operator_questions;
         ALTER TABLE operator_questions_new RENAME TO operator_questions;
         CREATE UNIQUE INDEX IF NOT EXISTS operator_questions_one_open_per_item
            ON operator_questions(work_item_id) WHERE status IN ('pending_gatekeeper', 'open');
         CREATE INDEX IF NOT EXISTS operator_questions_by_item
            ON operator_questions(work_item_id, created_at);"
    ))?;

    // Dropping `operator_questions` drops triggers attached directly to it;
    // reinstall every trigger owned by earlier migrations that targets it.
    if has_board_changes {
        crate::board_projection_schema::migrate(conn)?;
    }
    if has_question_links {
        conn.execute_batch(
            "INSERT INTO operator_question_links SELECT * FROM _gatekeeper_migr_oq_links;
             DROP TABLE _gatekeeper_migr_oq_links;",
        )?;
        crate::question_dedup::migrate(conn)?;
    }
    if has_promotion_notifications {
        crate::question_dedup::migrate_promotion_notifications(conn)?;
    }

    Ok(())
}

/// Engine reason churn must leave questions available to the fail-open sweep,
/// while human and non-engine coordinator/maintenance actors (`boss`, `human`,
/// `boothby`, `progression`) still override active gatekeeper holds.
pub(super) fn migrate_preserve_questions(conn: &Connection) -> Result<()> {
    let engine = boss_protocol::LAST_STATUS_ACTOR_ENGINE;
    let triggers_sql = format!(
        "DROP TRIGGER IF EXISTS operator_questions_task_override;
         CREATE TRIGGER operator_questions_task_override
         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT OLD.deleted_at
           OR NEW.status IS NOT OLD.status
           OR NEW.blocked_reason IS NOT OLD.blocked_reason
         BEGIN
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = CASE
                 WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                 WHEN NEW.status != 'blocked' THEN 'status_edited'
                 ELSE 'reason_edited' END
             WHERE work_item_id = NEW.id
               AND status IN ('open', 'pending_gatekeeper')
               AND (status = 'open'
                 OR NEW.deleted_at IS NOT NULL
                 OR COALESCE((SELECT actor FROM task_status_audit_context), '{engine}') != '{engine}')
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')
                       OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));
         END;

         DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
         CREATE TRIGGER gatekeeper_events_task_override
         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT OLD.deleted_at
           OR NEW.status IS NOT OLD.status
           OR NEW.blocked_reason IS NOT OLD.blocked_reason
         BEGIN
             UPDATE gatekeeper_events
             SET state = 'resolved',
                 disposition = 'superseded_by_operator',
                 resolved_at = strftime('%s', 'now')
             WHERE work_item_id = NEW.id
               AND state IN ('queued', 'evaluating')
               AND trigger_kind != 'unparkable_question'
               AND (NEW.deleted_at IS NOT NULL
                 OR COALESCE((SELECT actor FROM task_status_audit_context), '{engine}') != '{engine}')
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));
         END;"
    );
    conn.execute_batch(&triggers_sql)?;

    if table_exists(conn, "operator_question_links")? {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS operator_question_links_canonical_withdrawn;
             CREATE TRIGGER operator_question_links_canonical_withdrawn
             AFTER UPDATE OF status ON operator_questions
             WHEN OLD.status = 'open'
               AND NEW.status = 'withdrawn'
               AND COALESCE(NEW.withdrawn_reason, '') != 'dismissed'
             BEGIN
                 UPDATE operator_question_links
                 SET status = 'withdrawn',
                     withdrawn_reason = 'canonical_withdrawn',
                     resolved_at = strftime('%s', 'now')
                 WHERE canonical_question_id = NEW.id
                   AND status = 'open'
                   AND NOT EXISTS (
                       SELECT 1 FROM tasks t
                       WHERE t.id = operator_question_links.work_item_id
                         AND t.deleted_at IS NULL
                         AND t.status NOT IN ('done', 'archived')
                   );

                 INSERT INTO operator_questions
                     (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
                 SELECT
                     'oq_prom_' || l.id,
                     l.work_item_id,
                     l.execution_id,
                     l.proposal_id,
                     COALESCE(l.question_json, NEW.question_json),
                     'open',
                     NULL,
                     l.created_at,
                     NEW.stuck_classification
                 FROM operator_question_links l
                 WHERE l.canonical_question_id = NEW.id
                   AND l.status = 'open'
                   AND NOT EXISTS (
                       SELECT 1 FROM operator_questions q2
                       WHERE q2.work_item_id = l.work_item_id
                         AND q2.status IN ('open', 'pending_gatekeeper')
                   )
                 ORDER BY l.created_at ASC, l.id ASC
                 LIMIT 1;

                 UPDATE operator_question_links
                 SET status = 'withdrawn',
                     withdrawn_reason = 'promoted_to_canonical',
                     resolved_at = strftime('%s', 'now')
                 WHERE canonical_question_id = NEW.id
                   AND status = 'open'
                   AND EXISTS (
                       SELECT 1 FROM operator_questions q
                       WHERE q.id = 'oq_prom_' || operator_question_links.id
                   );

                 UPDATE operator_question_links
                 SET canonical_question_id = (
                     SELECT q.id FROM operator_questions q
                     JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id
                     WHERE pl.canonical_question_id = NEW.id
                       AND pl.withdrawn_reason = 'promoted_to_canonical'
                       AND q.status = 'open'
                     ORDER BY pl.created_at ASC, pl.id ASC
                     LIMIT 1
                 )
                 WHERE canonical_question_id = NEW.id
                   AND status = 'open'
                   AND EXISTS (
                       SELECT 1 FROM operator_questions q
                       JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id
                       WHERE pl.canonical_question_id = NEW.id
                         AND pl.withdrawn_reason = 'promoted_to_canonical'
                         AND q.status = 'open'
                   );

                 UPDATE tasks
                 SET blocked_detail = (
                     SELECT json_extract(q.question_json, '$.text')
                     FROM operator_questions q
                     WHERE q.work_item_id = tasks.id AND q.status = 'open'
                     ORDER BY q.created_at DESC, q.id DESC
                     LIMIT 1
                 )
                 WHERE status = 'blocked'
                   AND blocked_reason = 'awaiting_operator_answer'
                   AND id IN (
                       SELECT pl.work_item_id FROM operator_question_links pl
                       WHERE pl.canonical_question_id = NEW.id
                         AND pl.withdrawn_reason = 'promoted_to_canonical'
                   );

                 UPDATE tasks
                 SET blocked_detail = (
                     SELECT 'Waiting on shared question on \"' || COALESCE(NULLIF(TRIM(ct.name), ''), 'another item') || '\": ' || json_extract(q.question_json, '$.text')
                     FROM operator_question_links l
                     JOIN operator_questions q ON q.id = l.canonical_question_id
                     JOIN tasks ct ON ct.id = q.work_item_id
                     WHERE l.work_item_id = tasks.id AND l.status = 'open' AND q.status = 'open'
                     ORDER BY l.created_at DESC, l.id DESC
                     LIMIT 1
                 )
                 WHERE status = 'blocked'
                   AND blocked_reason = 'awaiting_operator_answer'
                   AND id IN (
                       SELECT l.work_item_id FROM operator_question_links l
                       JOIN operator_question_links pl ON l.canonical_question_id = 'oq_prom_' || pl.id
                       WHERE pl.canonical_question_id = NEW.id
                         AND pl.withdrawn_reason = 'promoted_to_canonical'
                         AND l.status = 'open'
                   );

                 UPDATE operator_question_links
                 SET status = 'withdrawn',
                     withdrawn_reason = 'canonical_withdrawn',
                     resolved_at = strftime('%s', 'now')
                 WHERE canonical_question_id = NEW.id
                   AND status = 'open';
             END;",
        )?;
    }

    Ok(())
}

#[cfg(test)]
pub(crate) fn restore_pre_audit_triggers_for_upgrade_test(conn: &Connection) {
    conn.execute_batch(TASK_OVERRIDE_TRIGGERS_SQL).unwrap();
    conn.execute(
        "DELETE FROM schema_migrations WHERE id = '20261204_2310_preserve_gatekeeper_questions'",
        [],
    )
    .unwrap();
}
