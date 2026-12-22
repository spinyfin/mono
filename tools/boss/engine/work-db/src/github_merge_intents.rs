//! `github_merge_intents` DAO: the durable record that a GitHub-native
//! `gh pr merge --auto --squash` succeeded for one precise PR head.
//!
//! GitHub's merge-queue and auto-merge projections are asynchronously
//! materialized. A just-successful command therefore outranks an immediately
//! empty probe until the poller observes an actual dequeue or terminal merge.

use super::*;
use crate::merge_conflict_handoff::GITHUB_SUBMISSION_CONFLICTED;

/// One `github_merge_intents` row.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GithubMergeIntent {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    /// `active` while GitHub has not supplied terminal/dequeue evidence;
    /// `merged`, `closed`, `dequeued`, or `head_advanced` after that
    /// evidence arrives. Engine-side endings are `cancelled` (the request was
    /// withdrawn with nothing left armed), `disarm_pending` (the request was
    /// stopped or cancelled while GitHub still had a queued or automatic
    /// merge; the poller must withdraw it) and
    /// `conflict_resolution_stopped` (stopped, nothing left armed).
    /// `rearm_failed` marks a request whose auto-merge could not be turned
    /// back on after a predecessor's disarm, and
    /// [`GITHUB_SUBMISSION_CONFLICTED`] one refused for a merge conflict.
    pub status: String,
    pub created_at: String,
}

/// The exact GitHub-native merge request that succeeded.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct GithubMergeIntentInsertInput {
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    /// The confirmation snapshot (see `remember_confirmed_merge_revisions`)
    /// taken for the request GitHub accepted; it is tied to the recorded intent.
    pub confirmation_request_id: Option<String>,
}

/// Whether recording a successful request changed the Merging projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubMergeIntentRecordOutcome {
    pub inserted: bool,
    pub merge_queue_state_changed: bool,
}

const GITHUB_MERGE_INTENT_COLUMNS: &str = "id, work_item_id, pr_url, head_sha, status, created_at";

/// Record the request on the caller's transaction (see
/// [`WorkDb::record_github_merge_intent`]).
pub(crate) fn record_github_merge_intent_in_tx(
    tx: &Connection,
    input: &GithubMergeIntentInsertInput,
    merge_queue_detail: &str,
) -> Result<GithubMergeIntentRecordOutcome> {
    let id = next_id("gmi");
    let now = now_string();
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO github_merge_intents
            (id, work_item_id, pr_url, head_sha, status, created_at)
         VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
        params![id, input.work_item_id, input.pr_url, input.head_sha, now],
    )? > 0;

    if !inserted {
        let active = query_active_github_merge_intent(tx, &input.work_item_id)?;
        match active {
            Some(active) if active.pr_url == input.pr_url && active.head_sha == input.head_sha => {}
            Some(active) => {
                bail!(
                    "a GitHub merge intent is already active for {} at {}; cannot record {} at {}",
                    active.pr_url,
                    active.head_sha,
                    input.pr_url,
                    input.head_sha,
                );
            }
            None => bail!(
                "GitHub merge intent insert was ignored but no active intent was found for {}",
                input.work_item_id,
            ),
        }
    }

    if let Some(request_id) = input.confirmation_request_id.as_deref()
        && let Some(active) = query_active_github_merge_intent(tx, &input.work_item_id)?
    {
        crate::merge_conflict_merging::link_confirmed_request_to_intent(tx, request_id, &active.id)?;
    }

    // A locally held request now has a GitHub-owned submission. Clear its
    // continuation marker in the same transaction as the submission record.
    tx.execute(
        "UPDATE merge_intents SET reason = NULL, detail = NULL
         WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'
           AND (reason = 'waiting_for_checks' OR id IN (SELECT intent_id FROM merge_github_retries))",
        params![input.work_item_id, input.pr_url],
    )?;
    tx.execute(
        "DELETE FROM merge_github_retries WHERE intent_id IN (
            SELECT id FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'
        )",
        params![input.work_item_id, input.pr_url],
    )?;
    crate::merge_blocking::clear_github_queue_departure(tx, &input.work_item_id, &input.pr_url)?;

    let changed = tx.execute(
        "UPDATE tasks
         SET merge_queue_state = 'queued', merge_queue_detail = ?2
         WHERE id = ?1
           AND deleted_at IS NULL
           AND (merge_queue_state IS NOT 'queued' OR merge_queue_detail IS NOT ?2)",
        params![input.work_item_id, merge_queue_detail],
    )? > 0;
    Ok(GithubMergeIntentRecordOutcome {
        inserted,
        merge_queue_state_changed: changed,
    })
}

fn map_github_merge_intent(row: &Row<'_>) -> rusqlite::Result<GithubMergeIntent> {
    Ok(GithubMergeIntent {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        pr_url: row.get(2)?,
        head_sha: row.get(3)?,
        status: row.get(4)?,
        created_at: row.get(5)?,
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Atomically record a successful GitHub-native merge request and place
    /// its card in Merging. A duplicate for the same PR/head is harmless;
    /// one for a different live PR/head is an error rather than a false
    /// success for a request that was never recorded.
    pub fn record_github_merge_intent(
        &self,
        input: GithubMergeIntentInsertInput,
        merge_queue_detail: &str,
    ) -> Result<GithubMergeIntentRecordOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = record_github_merge_intent_in_tx(&tx, &input, merge_queue_detail)?;
        tx.commit()?;
        Ok(outcome)
    }

    /// The active GitHub-native intent for this exact task and PR.
    pub fn get_active_github_merge_intent(
        &self,
        work_item_id: &str,
        pr_url: &str,
    ) -> Result<Option<GithubMergeIntent>> {
        let conn = self.connect()?;
        query_active_github_merge_intent_for_pr(&conn, work_item_id, pr_url)
    }

    /// Retire an active intent when the PR itself reaches a terminal state.
    /// The task terminal transition owns its queue-column clear; this records
    /// the corresponding durable fact so a future reopen/candidate cannot
    /// inherit a stale intent.
    ///
    /// A `merged` or `closed` retirement is the merge poller observing the
    /// PR's end, for every merge mechanism and whether or not a submission
    /// was still live. It ends the person's standing merge request too,
    /// while the card is still in review, so that record says which of the
    /// two happened.
    pub fn retire_github_merge_intent(&self, work_item_id: &str, pr_url: &str, status: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A head advance or a conflict refusal while conflicts are being
        // resolved retires the intent that named the old head, not the
        // request: the resolved head is re-armed for that same request, which
        // keeps its confirmation.
        let resolving: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND merge_queue_state = 'resolving_conflicts')",
            [work_item_id],
            |row| row.get(0),
        )?;
        let keeps_confirmation = matches!(status, "head_advanced" | GITHUB_SUBMISSION_CONFLICTED) && resolving;
        let rows = tx.execute(
            "UPDATE github_merge_intents
             SET status = ?3
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status IN ('active', 'disarm_pending')",
            params![work_item_id, pr_url, status],
        )?;
        if rows > 0 && !keeps_confirmation {
            if matches!(status, "merged" | "closed") {
                crate::merge_conflict_merging::forget_confirmed_revisions(&tx, work_item_id)?;
            } else {
                crate::merge_conflict_merging::forget_confirmed_for_intents(&tx, work_item_id, status)?;
            }
        }
        if matches!(status, "merged" | "closed") {
            crate::merge_intent::end_on_pr_terminal(&tx, work_item_id, pr_url, status == "merged")?;
            crate::merge_blocking::clear_github_queue_departure(&tx, work_item_id, pr_url)?;
        } else if status == "head_advanced" {
            crate::merge_intent::end_automatic_origin_in_tx(
                &tx,
                work_item_id,
                pr_url,
                &crate::merge_intent::MergeIntentEnd {
                    status: boss_protocol::MERGE_INTENT_INVALIDATED,
                    reason: boss_protocol::MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
                    detail: Some(crate::auto_merge_migration::HEAD_MOVE_DETAIL.into()),
                    decided_head_sha: None,
                },
            )?;
        }
        tx.commit()?;
        Ok(rows > 0)
    }

    /// Retire a precise intent and clear its card only when GitHub's timeline
    /// observed a dequeue for the same PR head. Absence is deliberately not a
    /// departure signal: immediate post-submit probes routinely have neither
    /// queue nor auto-merge fields populated yet.
    pub fn retire_github_merge_intent_on_dequeue(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head_sha: &str,
        event_created_at: i64,
    ) -> Result<Option<Option<String>>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let retired = tx.execute(
            "UPDATE github_merge_intents
             SET status = 'dequeued'
             WHERE work_item_id = ?1
               AND pr_url = ?2
               AND head_sha = ?3
               AND status = 'active'
               AND CAST(created_at AS INTEGER) < ?4
               AND NOT EXISTS (SELECT 1 FROM tasks WHERE id = ?1 AND merge_queue_state = 'resolving_conflicts')",
            params![work_item_id, pr_url, head_sha, event_created_at],
        )?;
        if retired == 0 {
            tx.commit()?;
            return Ok(None);
        }
        crate::merge_conflict_merging::forget_confirmed_for_intents(&tx, work_item_id, "dequeued")?;
        crate::merge_intent::end_automatic_origin_in_tx(
            &tx,
            work_item_id,
            pr_url,
            &crate::merge_intent::MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_INVALIDATED,
                reason: boss_protocol::MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
                detail: Some("Automatic merge ended: the PR left the merge queue. It must qualify again.".into()),
                decided_head_sha: None,
            },
        )?;
        let prior_merge_queue_state = tx
            .query_row(
                "SELECT merge_queue_state FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                params![work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        tx.execute(
            "UPDATE tasks
             SET merge_queue_state = NULL, merge_queue_detail = NULL
             WHERE id = ?1 AND deleted_at IS NULL",
            params![work_item_id],
        )?;
        tx.commit()?;
        Ok(Some(prior_merge_queue_state))
    }

    /// Restore `'queued'` when a live GitHub-native intent's card was
    /// already cleared. No-op when the lane is already set. Replaces a
    /// stored GitHub blob that has no `section_order` (the locally-pending
    /// shape) so the card sorts with other queued members instead of last.
    pub fn reassert_github_merge_queue_if_cleared(&self, work_item_id: &str, merge_queue_detail: &str) -> Result<bool> {
        let conn = self.connect()?;
        let stored: Option<Option<String>> = conn
            .query_row(
                "SELECT merge_queue_detail FROM tasks
                 WHERE id = ?1 AND deleted_at IS NULL AND merge_queue_state IS NULL",
                params![work_item_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(stored_detail) = stored else {
            return Ok(false);
        };
        let detail = match stored_detail.as_deref() {
            None => merge_queue_detail,
            Some(raw) if boss_engine_storage_values::merge_queue_section::github_detail_lacks_section_order(raw) => {
                merge_queue_detail
            }
            Some(raw) => raw,
        };
        let rows = conn.execute(
            "UPDATE tasks
             SET merge_queue_state = 'queued',
                 merge_queue_detail = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND merge_queue_state IS NULL",
            params![work_item_id, detail],
        )?;
        Ok(rows > 0)
    }
}

pub(crate) fn query_active_github_merge_intent(
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<GithubMergeIntent>> {
    let sql = format!(
        "SELECT {GITHUB_MERGE_INTENT_COLUMNS} FROM github_merge_intents \
         WHERE work_item_id = ?1 AND status = 'active'"
    );
    let mut stmt = conn.prepare(&sql)?;
    Ok(stmt
        .query_row(params![work_item_id], map_github_merge_intent)
        .optional()?)
}

fn query_active_github_merge_intent_for_pr(
    conn: &Connection,
    work_item_id: &str,
    pr_url: &str,
) -> Result<Option<GithubMergeIntent>> {
    let sql = format!(
        "SELECT {GITHUB_MERGE_INTENT_COLUMNS} FROM github_merge_intents \
         WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'"
    );
    let mut stmt = conn.prepare(&sql)?;
    Ok(stmt
        .query_row(params![work_item_id, pr_url], map_github_merge_intent)
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_db() -> WorkDb {
        crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap()
    }

    fn seed_task(db: &WorkDb) -> String {
        let product = crate::test_support::create_test_product_named(db, "GitHub intent product");
        let task = crate::test_support::create_test_chore_manual(db, product.id, "GitHub intent task");
        task.id
    }

    #[test]
    fn record_preserves_one_active_intent_and_moves_card_to_merging() {
        let db = test_db();
        let task = seed_task(&db);
        let detail = r#"{\"position\":null,\"state\":null,\"enqueued_at\":null,\"section_order\":500000}"#;
        let first = db
            .record_github_merge_intent(
                GithubMergeIntentInsertInput::builder()
                    .work_item_id(task.clone())
                    .pr_url("https://github.com/acme/widgets/pull/1")
                    .head_sha("head-1")
                    .build(),
                detail,
            )
            .unwrap();
        assert!(first.inserted);
        assert!(first.merge_queue_state_changed);
        assert!(
            db.get_active_github_merge_intent(&task, "https://github.com/acme/widgets/pull/1")
                .unwrap()
                .is_some()
        );

        let duplicate = db
            .record_github_merge_intent(
                GithubMergeIntentInsertInput::builder()
                    .work_item_id(task.clone())
                    .pr_url("https://github.com/acme/widgets/pull/1")
                    .head_sha("head-1")
                    .build(),
                detail,
            )
            .unwrap();
        assert!(!duplicate.inserted);
        assert!(!duplicate.merge_queue_state_changed);
    }

    #[test]
    fn dequeue_requires_the_intent_head_and_clears_the_lane() {
        let db = test_db();
        let task = seed_task(&db);
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url("https://github.com/acme/widgets/pull/1")
                .head_sha("head-1")
                .build(),
            "{}",
        )
        .unwrap();
        // Pin the intent's `created_at` so the dequeue event below is
        // "later" by construction rather than by comparison with the live
        // clock the insert stamped (a fixed far-future event epoch would
        // flip this test on the day the real clock passed it).
        db.connect()
            .unwrap()
            .execute(
                "UPDATE github_merge_intents SET created_at = '100' WHERE work_item_id = ?1",
                params![task],
            )
            .unwrap();

        assert!(
            db.retire_github_merge_intent_on_dequeue(
                &task,
                "https://github.com/acme/widgets/pull/1",
                "other-head",
                200,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            db.get_active_github_merge_intent(&task, "https://github.com/acme/widgets/pull/1")
                .unwrap()
                .is_some()
        );

        assert_eq!(
            db.retire_github_merge_intent_on_dequeue(&task, "https://github.com/acme/widgets/pull/1", "head-1", 200,)
                .unwrap(),
            Some(Some("queued".to_owned()))
        );
        assert!(
            db.get_active_github_merge_intent(&task, "https://github.com/acme/widgets/pull/1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dequeue_compares_created_at_as_integer_not_text() {
        let db = test_db();
        let task = seed_task(&db);
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url("https://github.com/acme/widgets/pull/1")
                .head_sha("head-1")
                .build(),
            "{}",
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE github_merge_intents SET created_at = '9' WHERE work_item_id = ?1",
                params![task],
            )
            .unwrap();

        // TEXT: `'9' < '10'` is false (`'9' > '1'`). INTEGER: 9 < 10.
        assert_eq!(
            db.retire_github_merge_intent_on_dequeue(&task, "https://github.com/acme/widgets/pull/1", "head-1", 10,)
                .unwrap(),
            Some(Some("queued".to_owned()))
        );
    }

    #[test]
    fn reassert_queued_fills_a_cleared_lane_and_is_idempotent() {
        let db = test_db();
        let task = seed_task(&db);
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url("https://github.com/acme/widgets/pull/1")
                .head_sha("head-1")
                .build(),
            r#"{"section_order":1}"#,
        )
        .unwrap();
        assert!(
            !db.reassert_github_merge_queue_if_cleared(&task, r#"{"section_order":500000}"#)
                .unwrap()
        );
        let conn = db.connect().unwrap();
        let detail: String = conn
            .query_row(
                "SELECT merge_queue_detail FROM tasks WHERE id = ?1",
                params![task],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(detail, r#"{"section_order":1}"#);

        conn.execute(
            "UPDATE tasks SET merge_queue_state = NULL, merge_queue_detail = NULL WHERE id = ?1",
            params![task],
        )
        .unwrap();
        drop(conn);
        assert!(
            db.reassert_github_merge_queue_if_cleared(&task, r#"{"section_order":500000}"#)
                .unwrap()
        );
        let conn = db.connect().unwrap();
        let (state, detail): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
                params![task],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state.as_deref(), Some("queued"));
        assert_eq!(detail.as_deref(), Some(r#"{"section_order":500000}"#));
    }

    #[test]
    fn reassert_queued_replaces_a_pending_github_blob_that_lacks_section_order() {
        let db = test_db();
        let task = seed_task(&db);
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(task.clone())
                .pr_url("https://github.com/acme/widgets/pull/1")
                .head_sha("head-1")
                .build(),
            r#"{"source":"github","queue_url":"https://github.com/acme/widgets/queue/main"}"#,
        )
        .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET merge_queue_state = NULL,
                 merge_queue_detail = '{\"source\":\"github\",\"queue_url\":\"https://github.com/acme/widgets/queue/main\"}'
             WHERE id = ?1",
            params![task],
        )
        .unwrap();
        drop(conn);

        let queued = boss_engine_storage_values::merge_queue_section::queued_no_position_detail_with_url(Some(
            "https://github.com/acme/widgets/queue/main",
        ));
        assert!(db.reassert_github_merge_queue_if_cleared(&task, &queued).unwrap());
        let conn = db.connect().unwrap();
        let (state, detail): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
                params![task],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state.as_deref(), Some("queued"));
        let parsed: serde_json::Value = serde_json::from_str(detail.as_deref().unwrap()).unwrap();
        assert_eq!(parsed["section_order"], serde_json::json!(500_000));
        assert_eq!(
            parsed["queue_url"],
            serde_json::json!("https://github.com/acme/widgets/queue/main")
        );
    }
}
