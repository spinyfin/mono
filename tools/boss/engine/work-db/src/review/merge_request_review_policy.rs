//! Policy for authorising a current-head pre-merge AI review on an active merge request.
//!
//! When no merge request is waiting, `max_review_cycles` (and `single_review_pass`
//! when active) caps automatic review passes and records `skipped_cycle_cap`.
//! An active merge request whose next step is pre-merge AI review authorises a
//! review of the current PR head despite the cycle cap or a prior `stale_head`
//! verdict, while keeping automatic findings churn bounded.

use crate::*;

pub(crate) const KEY: &str = "merge_request_current_head_review";

/// SQL boolean mirroring the `merge_request_current_head_review` runtime kill switch.
/// Missing metadata keeps the default-on behaviour enabled.
pub(crate) const ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_request_current_head_review'), 1)";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(&format!("SELECT {ENABLED_SQL}"), [], |row| row.get(0))?)
}

/// SQL boolean over a cycle-root id expression (`cycle_root_expr`) and an
/// optional head SHA expression (`head_expr`): true when `merge_request_current_head_review`
/// is enabled and `cycle_root_expr` has an active standing merge request whose
/// next step requires pre-merge AI review of that head (not parked, not already
/// handed off to a live queue submission, not an owner-override
/// `waiting_for_checks` press on its unchanged approved head, and not parked on
/// an owner confirmation decision for that head).
///
/// Uses `CROSS JOIN` from `tasks` (primary key) into `merge_intents_active_idx`
/// so plans stay O(1) index seeks with or without `sqlite_stat1`.
pub(crate) fn authorizes_head_review_sql(cycle_root_expr: &str, head_expr: Option<&str>) -> String {
    let upkeep = crate::parking::upkeep_eligible_task_sql("mr_root");
    let head_guards = match head_expr {
        Some(head) => format!(
            "AND NOT (COALESCE(mr_intent.reason, '') = 'waiting_for_checks'
                      AND COALESCE(mr_intent.approved_head_sha, '') = COALESCE({head}, ''))
             AND NOT (COALESCE(mr_intent.reason, '') = '{awaiting_owner}'
                      AND COALESCE(mr_intent.decided_head_sha, '') = COALESCE({head}, ''))",
            awaiting_owner = boss_protocol::MERGE_INTENT_REASON_AWAITING_OWNER_DECISION,
        ),
        None => "AND COALESCE(mr_intent.reason, '') != 'waiting_for_checks'".to_owned(),
    };
    format!(
        "({ENABLED_SQL}
          AND EXISTS (
              SELECT 1 FROM tasks mr_root
              CROSS JOIN merge_intents mr_intent
                ON mr_intent.work_item_id = mr_root.id AND mr_intent.status = '{active}'
              WHERE mr_root.id = {cycle_root_expr}
                AND mr_root.deleted_at IS NULL
                AND NULLIF(TRIM(mr_root.pr_url), '') IS NOT NULL
                AND +mr_root.pr_url = mr_intent.pr_url
                AND {upkeep}
                AND COALESCE(mr_intent.reason, '') != '{claimed}'
                {head_guards}
                AND NOT EXISTS (
                    SELECT 1 FROM github_merge_intents gmi
                    WHERE gmi.work_item_id = mr_root.id
                      AND gmi.pr_url = mr_intent.pr_url
                      AND gmi.status = 'active'
                )
                AND NOT EXISTS (
                    SELECT 1 FROM trunk_merge_intents tmi
                    WHERE tmi.work_item_id = mr_root.id
                      AND tmi.pr_url = mr_intent.pr_url
                      AND tmi.status = 'active'
                      AND COALESCE(tmi.last_trunk_state, '') != '{superseded_by_conflict}'
                )
          ))",
        active = boss_protocol::MERGE_INTENT_ACTIVE,
        claimed = crate::MERGE_INTENT_CLAIMED_REASON,
        superseded_by_conflict = crate::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
    )
}

pub(crate) fn authorizes_head_review_in_tx(
    conn: &Connection,
    cycle_root_id: &str,
    head_sha: Option<&str>,
) -> Result<bool> {
    match head_sha.filter(|sha| !sha.trim().is_empty()) {
        Some(head) => {
            let sql = format!("SELECT {}", authorizes_head_review_sql("?1", Some("?2")));
            Ok(conn.query_row(&sql, params![cycle_root_id, head], |row| row.get(0))?)
        }
        None => {
            let sql = format!("SELECT {}", authorizes_head_review_sql("?1", None));
            Ok(conn.query_row(&sql, params![cycle_root_id], |row| row.get(0))?)
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime `merge_request_current_head_review` flag at boot and on changes.
    pub fn set_merge_request_current_head_review(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![KEY, if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }

    /// Whether `merge_request_current_head_review` is enabled in `metadata`.
    pub fn merge_request_current_head_review_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        enabled(&conn)
    }

    /// Whether an active merge request on `cycle_root_id` authorises a pre-merge
    /// AI review of `head_sha` despite the review cycle cap.
    pub fn merge_request_authorizes_head_review(&self, cycle_root_id: &str, head_sha: Option<&str>) -> Result<bool> {
        let conn = self.connect()?;
        authorizes_head_review_in_tx(&conn, cycle_root_id, head_sha)
    }

    /// Clear a `waiting_for_review_fix` or `awaiting_delta_review` hold on the
    /// active merge request when post-cap findings churn is exhausted, so
    /// inserting the next findings revision ends the request via
    /// `merge_intents_end_on_revision`.
    pub(crate) fn release_post_cap_merge_intent_hold_if_exhausted(
        &self,
        cycle_root_id: &str,
        pr_url: &str,
        max_review_cycles: usize,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !post_cap_hold_exhausted_in_tx(&tx, cycle_root_id, pr_url, max_review_cycles)? {
            return Ok(false);
        }
        let changed = tx.execute(
            &format!(
                "UPDATE merge_intents
                 SET reason = NULL
                 WHERE work_item_id = ?1
                   AND pr_url = ?2
                   AND status = '{active}'
                   AND reason IN (?3, ?4)",
                active = boss_protocol::MERGE_INTENT_ACTIVE,
            ),
            params![
                cycle_root_id,
                pr_url,
                boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
                boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
            ],
        )?;
        if changed > 0 {
            let disarmed = tx.execute(
                "UPDATE github_merge_intents SET status = 'disarm_pending'
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
                params![cycle_root_id, pr_url],
            )?;
            if disarmed > 0 {
                tx.execute(
                    "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL
                     WHERE id = ?1 AND pr_url = ?2",
                    params![cycle_root_id, pr_url],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }
}

pub(crate) fn post_cap_hold_exhausted_in_tx(
    conn: &Connection,
    cycle_root_id: &str,
    pr_url: &str,
    max_review_cycles: usize,
) -> Result<bool> {
    if !enabled(conn)? {
        return Ok(false);
    }
    let review_cycle: i64 = conn
        .query_row(
            "SELECT review_cycle FROM tasks WHERE id = ?1",
            params![cycle_root_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    if (review_cycle as usize) < max_review_cycles {
        return Ok(false);
    }
    let Some((intent_reason, requested_at)): Option<(Option<String>, String)> = conn
        .query_row(
            &format!(
                "SELECT reason, created_at FROM merge_intents
                 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = '{active}'",
                active = boss_protocol::MERGE_INTENT_ACTIVE,
            ),
            params![cycle_root_id, pr_url],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };
    if !matches!(
        intent_reason.as_deref(),
        Some(
            boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX
                | boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW
        )
    ) {
        return Ok(false);
    }
    let has_prior_held_findings_revision: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(
                SELECT 1 FROM tasks
                WHERE parent_task_id = ?1
                  AND kind = 'revision'
                  AND deleted_at IS NULL
                  AND archived_at IS NULL
                  AND created_via LIKE '{prefix}%'
                  AND created_via NOT LIKE 'pr_review:scope%'
                  AND created_via NOT LIKE '{post_merge}%'
                  AND CAST(created_at AS INTEGER) >= CAST(?2 AS INTEGER)
                  AND id NOT IN (
                      SELECT cleared.value
                      FROM merge_intent_review_attempts a
                      JOIN merge_intents mi ON mi.id = a.intent_id,
                           json_each(CASE WHEN json_valid(a.detail) THEN a.detail ELSE '{{}}' END, '$.cleared_revisions') cleared
                      WHERE mi.work_item_id = ?1 AND mi.status = 'active'
                        AND a.head_sha = mi.approved_head_sha AND a.error_class = 'delta_review_approved'
                  )
            )",
            prefix = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
            post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
        ),
        params![cycle_root_id, requested_at],
        |row| row.get(0),
    )?;
    Ok(has_prior_held_findings_revision)
}
