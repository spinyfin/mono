//! Independent UTC migration for automatic merge decisions, PR/repo controls,
//! and merge-intent origin. Shipped bodies of earlier merge-intent migrations
//! stay frozen; this entry replaces live triggers after the new columns exist.
use super::*;
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_REASON_BLOCKED, MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
};

pub(super) const MIGRATION_ID: &str = "20261209_0022_auto_merge";
pub(super) const REVISION_HOLD_MIGRATION_ID: &str = "20261211_0410_auto_merge_revision_hold";

/// Combine automatic-origin invalidation with human review-fix continuation
/// after the review-fix hold migration has installed its historical trigger.
pub(super) fn migrate_revision_hold(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision; {}",
        revision_hold_trigger()
    ))?;
    Ok(())
}

pub(crate) fn revision_hold_trigger() -> String {
    let trigger = origin_aware_revision_trigger().replace(
        "Review the result, then merge again.'",
        "The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'",
    );
    let hold = format!("AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%'");
    trigger.replace(
        &hold,
        &format!(
            "{hold}
             AND NOT (
                 NEW.created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
                 AND NEW.created_via NOT LIKE 'pr_review:scope%'
                 AND NEW.created_via NOT LIKE '{post_merge}%'
                 AND COALESCE(reason, '') = '{waiting}'
             )",
            post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
            waiting = boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
        ),
    )
}

pub(crate) const HEAD_MOVE_DETAIL: &str =
    "Automatic merge ended: the PR head changed. The new head must qualify again.";
pub(crate) const ACTIVE_STATUSES_SQL: &str = "'proposed', 'accepted', 'armed'";
pub(crate) const REVISION_DETAIL: &str = "Automatic merge ended: a revision started. The new head must qualify again.";
pub(crate) const WRITER_DETAIL: &str =
    "Automatic merge ended: a branch-writing execution changed. The new head must qualify again.";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(&TABLES_SQL.replace("{ACTIVE_STATUSES_SQL}", ACTIVE_STATUSES_SQL))?;
    if !crate::schema_init::table_has_column(conn, "merge_intents", "origin")? {
        conn.execute_batch(
            "ALTER TABLE merge_intents ADD COLUMN origin TEXT NOT NULL DEFAULT 'unknown'
                CHECK (origin IN ('human', 'automatic', 'unknown'))",
        )?;
    }
    if !crate::schema_init::table_has_column(conn, "merge_intents", "decision_id")? {
        conn.execute_batch(
            "ALTER TABLE merge_intents ADD COLUMN decision_id TEXT
                REFERENCES auto_merge_decisions(id)",
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS merge_intents_automatic_active_idx
            ON merge_intents(work_item_id, pr_url)
            WHERE status = 'active' AND origin = 'automatic';
         CREATE INDEX IF NOT EXISTS merge_intents_by_decision
            ON merge_intents(decision_id)
            WHERE decision_id IS NOT NULL;",
    )?;
    install_origin_aware_triggers(conn)?;
    crate::merge_intent_audit::install_lifecycle_triggers_with_provenance(conn)?;
    Ok(())
}

const TABLES_SQL: &str = "
CREATE TABLE IF NOT EXISTS auto_merge_decisions (
    id                      TEXT PRIMARY KEY,
    work_item_id            TEXT NOT NULL,
    pr_url                  TEXT NOT NULL,
    head_sha                TEXT NOT NULL,
    base_sha                TEXT,
    diff_digest             TEXT,
    policy_version          TEXT NOT NULL,
    policy_digest           TEXT NOT NULL,
    policy_bytes            TEXT NOT NULL,
    criterion_results_json  TEXT NOT NULL,
    verdict                 TEXT NOT NULL CHECK (verdict IN ('propose', 'decline', 'abstain')),
    category                TEXT,
    reason                  TEXT,
    evidence_refs_json      TEXT,
    evaluator_session_id    TEXT,
    evaluator_model         TEXT,
    prompt_version          TEXT,
    assessed_at             TEXT NOT NULL,
    mode                    TEXT NOT NULL CHECK (mode IN ('observe', 'enforce')),
    evidence_generation     INTEGER NOT NULL,
    created_at              TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS auto_merge_decisions_by_item
    ON auto_merge_decisions(work_item_id, assessed_at);
CREATE INDEX IF NOT EXISTS auto_merge_decisions_by_pr
    ON auto_merge_decisions(pr_url, assessed_at);
CREATE UNIQUE INDEX IF NOT EXISTS auto_merge_decisions_dedup
    ON auto_merge_decisions(pr_url, head_sha, policy_digest, evidence_generation);

CREATE TABLE IF NOT EXISTS auto_merge_decision_lifecycle (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    decision_id  TEXT NOT NULL REFERENCES auto_merge_decisions(id),
    event        TEXT NOT NULL,
    at           TEXT NOT NULL,
    reason       TEXT,
    intent_id    TEXT,
    detail       TEXT
);
CREATE INDEX IF NOT EXISTS auto_merge_lifecycle_by_decision
    ON auto_merge_decision_lifecycle(decision_id, id);

CREATE TABLE IF NOT EXISTS auto_merge_current (
    pr_url               TEXT PRIMARY KEY,
    decision_id          TEXT NOT NULL REFERENCES auto_merge_decisions(id),
    work_item_id         TEXT NOT NULL,
    status               TEXT NOT NULL,
    evidence_generation  INTEGER NOT NULL,
    policy_digest        TEXT NOT NULL,
    head_sha             TEXT NOT NULL,
    intent_id            TEXT,
    updated_at           TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS auto_merge_current_active
    ON auto_merge_current(work_item_id, evidence_generation)
    WHERE status IN ({ACTIVE_STATUSES_SQL});
CREATE INDEX IF NOT EXISTS auto_merge_current_by_decision
    ON auto_merge_current(decision_id);

CREATE TABLE IF NOT EXISTS auto_merge_controls (
    id          TEXT PRIMARY KEY,
    scope_kind  TEXT NOT NULL CHECK (scope_kind IN ('pr_veto', 'repo_incident_hold')),
    scope_key   TEXT NOT NULL,
    generation  INTEGER NOT NULL,
    active      INTEGER NOT NULL DEFAULT 1,
    actor       TEXT NOT NULL,
    reason      TEXT,
    created_at  TEXT NOT NULL,
    cleared_at  TEXT,
    cleared_by  TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS auto_merge_controls_active_scope
    ON auto_merge_controls(scope_kind, scope_key) WHERE active = 1;
CREATE INDEX IF NOT EXISTS auto_merge_controls_by_scope
    ON auto_merge_controls(scope_kind, scope_key, generation);

CREATE TABLE IF NOT EXISTS auto_merge_control_epoch (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    epoch     INTEGER NOT NULL
);
INSERT OR IGNORE INTO auto_merge_control_epoch(singleton, epoch) VALUES (1, 0);
";

fn install_origin_aware_triggers(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision;
         DROP TRIGGER IF EXISTS merge_intents_end_automatic_on_head_move;
         DROP TRIGGER IF EXISTS auto_merge_intent_lifecycle;
         {revision}
         {head_move}
         {lifecycle}",
        revision = origin_aware_revision_trigger(),
        head_move = automatic_head_move_trigger(),
        lifecycle = automatic_intent_lifecycle_trigger(),
    ))?;
    Ok(())
}

fn origin_aware_revision_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_end_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            UPDATE merge_intents SET
                status = '{MERGE_INTENT_INVALIDATED}',
                reason = '{MERGE_INTENT_REASON_NON_REMEDIATION_REVISION}',
                detail = CASE
                    WHEN origin = 'automatic' THEN '{REVISION_DETAIL}'
                    WHEN NEW.created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
                        THEN 'Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.'
                    ELSE 'Merge request ended: a revision started that is not an automatic CI or conflict fix. Review the result, then merge again.'
                END,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}'
              AND (
                    origin = 'automatic'
                    OR (
                        NEW.created_via NOT LIKE '{CREATED_VIA_CI_FIX_PREFIX}%'
                        AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%'
                    )
                  );
         END;"
    )
}

fn automatic_head_move_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_end_automatic_on_head_move
         AFTER UPDATE OF pr_head_sha ON tasks
         WHEN NEW.pr_head_sha IS NOT OLD.pr_head_sha
         BEGIN
            UPDATE merge_intents SET
                status = '{MERGE_INTENT_INVALIDATED}',
                reason = '{MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION}',
                detail = '{HEAD_MOVE_DETAIL}',
                decided_head_sha = NEW.pr_head_sha,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.id
              AND status = '{MERGE_INTENT_ACTIVE}'
              AND origin = 'automatic';
         END;"
    )
}

fn automatic_intent_lifecycle_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS auto_merge_intent_lifecycle
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = '{MERGE_INTENT_ACTIVE}'
          AND NEW.origin = 'automatic'
          AND NEW.decision_id IS NOT NULL
          AND NEW.status IS NOT OLD.status
          AND EXISTS (
              SELECT 1 FROM auto_merge_current
              WHERE decision_id = NEW.decision_id
                AND status IN ({ACTIVE_STATUSES_SQL})
          )
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle
                (decision_id, event, at, reason, intent_id, detail)
            VALUES (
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
            );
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
         END;"
    )
}

/// Fixtures that reconstruct the pre-auto-merge schema must remove its
/// observers and columns too.
#[cfg(test)]
pub(crate) fn drop_for_upgrade_test(conn: &Connection) {
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS auto_merge_decision_guard_task;
         DROP TRIGGER IF EXISTS auto_merge_decision_guard_revision;
         DROP TRIGGER IF EXISTS auto_merge_decision_guard_writer;
         DROP TRIGGER IF EXISTS auto_merge_decision_guard_writer_state;
         DROP TRIGGER IF EXISTS auto_merge_decision_guard_revision_state;
         DROP TRIGGER IF EXISTS merge_intents_end_on_revision;
         DROP TRIGGER IF EXISTS merge_intents_end_automatic_on_head_move;
         DROP TRIGGER IF EXISTS merge_intents_withdraw_submission_on_end;
         DROP TRIGGER IF EXISTS auto_merge_intent_lifecycle;",
    )
    .unwrap();
    crate::merge_intent_audit::drop_lifecycle_triggers(conn).unwrap();
    conn.execute_batch(
        "DROP INDEX IF EXISTS merge_intents_automatic_active_idx;
         DROP INDEX IF EXISTS merge_intents_by_decision;",
    )
    .unwrap();
    if crate::schema_init::table_has_column(conn, "merge_intents", "decision_id").unwrap() {
        conn.execute_batch("ALTER TABLE merge_intents DROP COLUMN decision_id")
            .unwrap();
    }
    if crate::schema_init::table_has_column(conn, "merge_intents", "origin").unwrap() {
        conn.execute_batch("ALTER TABLE merge_intents DROP COLUMN origin")
            .unwrap();
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS auto_merge_current;
         DROP TABLE IF EXISTS auto_merge_decision_lifecycle;
         DROP TABLE IF EXISTS auto_merge_controls;
         DROP TABLE IF EXISTS auto_merge_control_epoch;
         DROP TABLE IF EXISTS auto_merge_decisions;",
    )
    .unwrap();
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_end_on_revision;
         {}",
        crate::merge_intent::lasting_revision_trigger()
    ))
    .unwrap();
    crate::merge_intent_audit::migrate(conn).unwrap();
    conn.execute(
        "DELETE FROM schema_migrations WHERE id IN (?1, '20261209_0145_auto_merge_decision_guards', ?2, ?3)",
        [
            MIGRATION_ID,
            REVISION_HOLD_MIGRATION_ID,
            crate::merge_end_withdrawal::MIGRATION_ID,
        ],
    )
    .unwrap();
}

/// Install triggers that invalidate current decisions and automatic intents
/// when the task, a revision, or a writer execution changes.
pub(super) fn migrate_decision_guards(conn: &Connection) -> Result<()> {
    let read_only = crate::pr_terminal_watch::READ_ONLY_EXECUTION_KINDS_SQL;
    let remediation_blocked = crate::merge_intent::REMEDIATION_BLOCKED_REASONS;
    let task_blocked_detail = "Automatic merge ended: this item became blocked. It must qualify again.";
    // Task and revision-insert events already have dedicated triggers
    // (`merge_intents_follow_task`, `merge_intents_end_automatic_on_head_move`,
    // and `merge_intents_end_on_revision`) that end active automatic intents
    // with cause-specific status, reason, detail and `decided_head_sha`, and
    // feed `auto_merge_intent_lifecycle`. These guards only invalidate
    // `'proposed'` decisions on those overlapping events, plus the disjoint
    // remediation-blocked case that `merge_intents_follow_task` leaves active
    // for human requests.
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS auto_merge_decision_guard_task;
         CREATE TRIGGER auto_merge_decision_guard_task
         AFTER UPDATE OF status, blocked_reason, pr_url, parked_at, deleted_at, review_required_state, pr_head_sha ON tasks
         WHEN NEW.status != 'in_review' OR NEW.pr_url IS NOT OLD.pr_url OR NEW.parked_at IS NOT NULL OR NEW.deleted_at IS NOT NULL OR NEW.review_required_state = 'changes_requested' OR NEW.pr_head_sha IS NOT OLD.pr_head_sha
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
            SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'task_changed', intent_id,
                   'Automatic merge ended: the task or PR changed. It must qualify again.'
            FROM auto_merge_current WHERE work_item_id = NEW.id AND status = 'proposed';
            UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
            WHERE work_item_id = NEW.id AND status = 'proposed';
            UPDATE merge_intents SET status = '{MERGE_INTENT_INVALIDATED}', reason = '{MERGE_INTENT_REASON_BLOCKED}',
                detail = '{task_blocked_detail}', ended_at = strftime('%s', 'now'), fix_owed_since = NULL
            WHERE work_item_id = NEW.id AND status = '{MERGE_INTENT_ACTIVE}' AND origin = 'automatic'
              AND NEW.status = 'blocked'
              AND COALESCE(NEW.blocked_reason, '') IN ({remediation_blocked})
              AND NEW.deleted_at IS NULL
              AND NEW.pr_url IS OLD.pr_url
              AND NEW.pr_head_sha IS OLD.pr_head_sha
              AND NEW.parked_at IS NULL
              AND COALESCE(NEW.review_required_state, '') != 'changes_requested';
         END;
         DROP TRIGGER IF EXISTS auto_merge_decision_guard_revision;
         CREATE TRIGGER auto_merge_decision_guard_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
            SELECT decision_id, 'invalidated', strftime('%s', 'now'), '{MERGE_INTENT_REASON_NON_REMEDIATION_REVISION}', intent_id, '{REVISION_DETAIL}'
            FROM auto_merge_current WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';
            UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
            WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';
         END;"
    ))?;
    // Revision state updates and branch-writing execution events have no
    // overlapping merge-intent triggers: end active automatic intents (letting
    // `auto_merge_intent_lifecycle` record the lifecycle event and update
    // `auto_merge_current`) and directly invalidate `'proposed'` decisions.
    let writer_condition = format!("NEW.kind NOT IN ({read_only})");
    let writer_state_condition = format!(
        "NEW.kind NOT IN ({read_only}) AND (NEW.status IS NOT OLD.status OR NEW.finished_at IS NOT OLD.finished_at OR NEW.pr_head_after IS NOT OLD.pr_head_after)"
    );
    for (name, operation, condition, item, reason, detail) in [
        (
            "revision_state",
            "UPDATE OF status ON tasks",
            "NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL AND NEW.status IS NOT OLD.status",
            "NEW.parent_task_id",
            MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
            REVISION_DETAIL,
        ),
        (
            "writer_state",
            "UPDATE OF status, finished_at, pr_head_after ON work_executions",
            writer_state_condition.as_str(),
            "NEW.work_item_id",
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            WRITER_DETAIL,
        ),
        (
            "writer",
            "INSERT ON work_executions",
            writer_condition.as_str(),
            "NEW.work_item_id",
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            WRITER_DETAIL,
        ),
    ] {
        conn.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS auto_merge_decision_guard_{name};
             CREATE TRIGGER auto_merge_decision_guard_{name}
             AFTER {operation} WHEN {condition}
             BEGIN
                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
                SELECT decision_id, 'invalidated', strftime('%s', 'now'), '{reason}', intent_id, '{detail}'
                FROM auto_merge_current WHERE work_item_id = {item} AND status = 'proposed';
                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
                WHERE work_item_id = {item} AND status = 'proposed';
                UPDATE merge_intents SET status = '{MERGE_INTENT_INVALIDATED}', reason = '{reason}',
                    detail = '{detail}', ended_at = strftime('%s', 'now'), fix_owed_since = NULL
                WHERE work_item_id = {item} AND status = '{MERGE_INTENT_ACTIVE}' AND origin = 'automatic';
             END;"
        ))?;
    }
    crate::merge_intent_audit::install_lifecycle_triggers_with_provenance(conn)?;
    Ok(())
}
