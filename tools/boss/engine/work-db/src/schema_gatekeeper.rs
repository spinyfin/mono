//! Independent UTC migration for the background coordinator gatekeeper:
//! `gatekeeper_events`, `gatekeeper_actions`, widened `operator_questions`
//! (`pending_gatekeeper` status, nullable `execution_id`/`proposal_id`,
//! `original_question_json`, `gatekeeper_event_id`, `complete_item_on_yes`),
//! updated `open_operator_questions` view with optional provenance, and
//! `operator_questions_task_override` / `gatekeeper_events_task_override`
//! triggers.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use crate::schema_init::{table_exists, table_has_column};

pub(super) const MIGRATION_ID: &str = "20261203_2105_background_coordinator_gatekeeper";
pub(super) const EVALUATION_ATTEMPTS_MIGRATION_ID: &str = "20261206_1600_gatekeeper_evaluation_attempts";
pub(super) const FOLLOWUP_MATERIALIZATIONS_MIGRATION_ID: &str = "20261209_0430_followup_materializations";
pub(super) const FOLLOWUP_PROPOSALS_TRIGGER_MIGRATION_ID: &str = "20261209_0415_gatekeeper_followup_proposals_trigger";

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

/// Prefer the origin's worker card when a candidate Raise is also open.
pub(crate) const OPEN_OPERATOR_QUESTIONS_WORKER_PREFERENCE_SQL: &str = "\
oq.id = COALESCE(
    (SELECT id FROM operator_questions
     WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'worker'),
    (SELECT id FROM operator_questions
     WHERE work_item_id = oq.work_item_id AND status = 'open'
       AND question_kind = 'candidate_review')
)";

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
    WHERE oq.status = 'open';
";

/// Recreate `open_operator_questions`. `extra_and` is AND-ed onto the open-row
/// filter so a later migration can prefer the worker card without copying the view.
pub(crate) fn install_open_operator_questions_view(conn: &Connection, extra_and: Option<&str>) -> Result<()> {
    let mut sql = OPEN_OPERATOR_QUESTIONS_VIEW_SQL.to_owned();
    if table_has_column(conn, "operator_questions", "question_kind")? {
        sql = sql.replace(
            "'id', oq.id,",
            "'id', oq.id,\n                'question_kind', COALESCE(oq.question_kind, 'worker'),",
        );
    }
    if let Some(clause) = extra_and {
        sql = sql.replace(
            "WHERE oq.status = 'open';",
            &format!("WHERE oq.status = 'open'\n               AND {clause};"),
        );
    }
    conn.execute_batch(&sql)?;
    wrap_open_operator_questions_forward_projection(conn)?;
    Ok(())
}

/// Attach coordinator-rewrite columns used by read-time projection.
///
/// Later migrations reinstall this view through [`install_open_operator_questions_view`];
/// wrapping here keeps `_forward_enabled` / `_forward_resolution` across those
/// reinstalls. No-ops when the wrap is already present or `gatekeeper_actions`
/// has not been created yet.
pub(crate) fn wrap_open_operator_questions_forward_projection(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "gatekeeper_actions")? {
        return Ok(());
    }
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'view' AND name = 'open_operator_questions'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(sql) = sql else {
        return Ok(());
    };
    if sql.contains("_forward_resolution") {
        return Ok(());
    }
    let (_, select) = sql.split_once(" AS").context("open question view has no SELECT")?;
    conn.execute_batch(&format!(
        "DROP VIEW open_operator_questions;
         CREATE VIEW open_operator_questions AS
         WITH legacy AS ({})
         SELECT legacy.work_item_id, json_patch(legacy.view_json, json_object(
             '_forward_enabled', COALESCE((SELECT value FROM metadata WHERE key = 'forwarded_question_rewrites'), 'true') != 'false',
             '_forward_resolution', json((SELECT json_extract(a.detail_json, '$.resolution')
                 FROM gatekeeper_actions a
                 WHERE a.gatekeeper_event_id = json_extract(legacy.view_json, '$.provenance.gatekeeper_event_id')
                   AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'
                 ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1))
         )) AS view_json FROM legacy;",
        select.trim().trim_end_matches(';'),
    ))?;
    Ok(())
}

/// Recreate `operator_questions_task_override`. `extra_and` is AND-ed onto the
/// row filter so a later migration can leave candidate Raises in place.
pub(crate) fn install_operator_questions_task_override(conn: &Connection, extra_and: Option<&str>) -> Result<()> {
    let engine = boss_protocol::LAST_STATUS_ACTOR_ENGINE;
    let extra = extra_and
        .map(|clause| format!("\n               AND ({clause})"))
        .unwrap_or_default();
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS operator_questions_task_override;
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
               AND status IN ('open', 'pending_gatekeeper'){extra}
               AND (status = 'open'
                 OR NEW.deleted_at IS NOT NULL
                 OR COALESCE((SELECT actor FROM task_status_audit_context), '{engine}') != '{engine}')
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')
                       OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));
         END;"
    ))?;
    Ok(())
}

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

    install_open_operator_questions_view(conn, None)?;
    conn.execute_batch(TASK_OVERRIDE_TRIGGERS_SQL)?;
    Ok(())
}

/// Count session-death requeues on `gatekeeper_events` so an evaluating turn
/// can return to the queue instead of failing open when the coordinator pane
/// restarts.
pub(super) fn migrate_evaluation_attempts(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "gatekeeper_events", "evaluation_attempts")? {
        conn.execute_batch("ALTER TABLE gatekeeper_events ADD COLUMN evaluation_attempts INTEGER NOT NULL DEFAULT 0")?;
    }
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
         DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
         DROP TRIGGER IF EXISTS candidate_raise_origin_deleted;
         DROP TRIGGER IF EXISTS origin_gaps_origin_deleted;",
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
/// `bg_coordinator`, `progression`) still override active gatekeeper holds.
pub(super) fn migrate_preserve_questions(conn: &Connection) -> Result<()> {
    let engine = boss_protocol::LAST_STATUS_ACTOR_ENGINE;
    install_operator_questions_task_override(conn, None)?;
    let events_trigger_sql = format!(
        "DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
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
               AND (NEW.deleted_at IS NOT NULL
                 OR COALESCE((SELECT actor FROM task_status_audit_context), '{engine}') != '{engine}')
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));
         END;"
    );
    conn.execute_batch(&events_trigger_sql)?;
    // Narrow the per-item uniqueness index to visible `open` cards so a second
    // execution's parkable `pending_gatekeeper` question can wait behind an
    // existing open card and promote onto the Kanban surface once the slot frees.
    conn.execute_batch(
        "DROP INDEX IF EXISTS operator_questions_one_open_per_item;
         CREATE UNIQUE INDEX operator_questions_one_open_per_item
             ON operator_questions(work_item_id) WHERE status = 'open';",
    )?;
    install_open_operator_questions_view(conn, None)?;

    if table_exists(conn, "operator_question_links")? {
        crate::question_dedup::install_canonical_withdrawn_trigger(conn, "q2.status = 'open'")?;
    }

    Ok(())
}

/// Follow-up proposal triage events outlive originating-task status transitions
/// and brief edits (follow-ups are often triaged while or after their source
/// task merges). Only soft-deleting the originating task supersedes an active
/// `followup_proposals` event.
pub(super) fn migrate_followup_proposals_trigger(conn: &Connection) -> Result<()> {
    install_followup_proposals_trigger(conn, false)
}

pub(crate) fn install_followup_proposals_trigger(conn: &Connection, protect_operator_edits: bool) -> Result<()> {
    let engine = boss_protocol::LAST_STATUS_ACTOR_ENGINE;
    let followup_exception = if protect_operator_edits {
        "1"
    } else {
        "trigger_kind != 'followup_proposals'"
    };
    let operator_exception = if protect_operator_edits {
        "1"
    } else {
        "NEW.deleted_at IS NOT NULL OR trigger_kind != 'followup_proposals'"
    };
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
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
                 OR ({followup_exception}
                   AND COALESCE((SELECT actor FROM task_status_audit_context), '{engine}') != '{engine}'))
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
             AND ({operator_exception})
             AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')
             AND (
               work_item_id = NEW.id
               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.id)
             );
         END;"
    ))?;
    Ok(())
}

/// Record materialization independently of attention answer state and restore
/// human edit precedence while allowing engine status transitions.
pub(super) fn migrate_followup_materializations(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS followup_materializations (
            attention_id TEXT PRIMARY KEY NOT NULL REFERENCES attentions(id),
            task_id TEXT NOT NULL REFERENCES tasks(id),
            question_id TEXT UNIQUE REFERENCES operator_questions(id)
         );
         INSERT OR IGNORE INTO followup_materializations (attention_id, task_id, question_id)
         SELECT json_extract(a.detail_json, '$.attention_id'), a.target_id,
                json_extract(a.detail_json, '$.question_id')
         FROM gatekeeper_actions a
         JOIN gatekeeper_events e ON e.id = a.gatekeeper_event_id
         WHERE e.trigger_kind = 'followup_proposals'
           AND a.action_kind IN ('create_followup', 'raise_card')
           AND json_extract(a.detail_json, '$.attention_id') IS NOT NULL;",
    )?;
    install_followup_proposals_trigger(conn, true)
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
