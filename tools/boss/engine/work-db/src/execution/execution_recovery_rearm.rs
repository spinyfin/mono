//! One-shot re-arm of work items wedged by a recovery failure that dispatch
//! can now repair. Older coordinators treated a pointer-integrity failure as
//! permanent and blocked the item with `execution_recovery_failed` and
//! `autostart = 0`, and every later execution recovers from the same
//! predecessor and failed identically. Once the engine learns to repair a
//! class of failure, the items it wedged can run again, but nothing would
//! ever restart them: this runs once per schema step, with the recognizer
//! for exactly the blocker texts that step made repairable.
//!
//! Schema 39 re-armed the false "not descended" failure (the ancestry check
//! compared change ids, so a divergent change made a pointer that really
//! descends from its baseline look unrelated). Schema 43 re-arms the three
//! failures dispatch now reconciles against engine-recorded pointers: a
//! stranded baseline, diverged heads, and a missing baseline bookmark.
//! Schema 59 re-arms missing or conflicted disposable PR aliases, which
//! dispatch now reconstructs from the authoritative GitHub head.

use boss_engine_recovery::execution_bookmark::NOT_DESCENDED_MESSAGE;

use crate::*;

/// The schema-39 recognizer: exactly the not-descended message followed by
/// the engine-created baseline `boss-base/exec_<id>`.
pub(crate) fn is_false_not_descended_blocker(detail: &str) -> bool {
    detail
        .strip_prefix(NOT_DESCENDED_MESSAGE)
        .and_then(|rest| rest.strip_prefix(" boss-base/exec_"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
}

/// The schema-59 recognizer: exact legacy failures about the local `pr/<n>`
/// alias that can be repaired once on upgrade. New repair failures
/// deliberately use different text, so they cannot re-arm forever.
pub(crate) fn is_legacy_pr_anchor_blocker(detail: &str) -> bool {
    let Some((number, suffix)) = detail
        .strip_prefix("PR head bookmark pr/")
        .and_then(|s| s.split_once(' '))
    else {
        return false;
    };
    !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
        && (suffix == "does not exist in the shared store; the bound-PR checkout must write it before reconciliation"
            || suffix == "must resolve to exactly one change; it is conflicted")
}

/// Items whose recorded blocker `recognizes` as repairable are moved back to
/// `todo` with autostart on. Failures outside this migration's recognizer
/// stay blocked: this step makes no claim that dispatch can repair them.
/// Historical steps use narrow recognizers. The fresh-start migration below
/// re-arms every recovery failure now that dispatch can archive unsafe work.
pub(crate) fn migrate(conn: &Connection, recognizes: fn(&str) -> bool) -> Result<usize> {
    let candidates: Vec<(String, String)> = {
        let mut statement = conn.prepare(
            "SELECT id, blocked_detail FROM tasks
             WHERE status = 'blocked'
               AND blocked_reason = 'execution_recovery_failed'
               AND blocked_detail IS NOT NULL
               AND deleted_at IS NULL",
        )?;
        statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let ids: Vec<String> = candidates
        .into_iter()
        .filter(|(_, detail)| recognizes(detail))
        .map(|(id, _)| id)
        .collect();
    for id in &ids {
        // Historical migrations (v039, v043, v059) call this before
        // `task_status_audit_context` exists. The ledger backfill attributes
        // the resulting rows once that table is created.
        conn.execute(
            "UPDATE tasks
             SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL, autostart = 1,
                 last_status_actor = 'engine', updated_at = ?2
             WHERE id = ?1",
            params![id, now_string()],
        )?;
    }
    let rearmed = ids.len();
    for id in ids {
        let Some(previous) = query_latest_execution_for_work_item(conn, &id)? else {
            continue;
        };
        if !previous.status.is_terminal() {
            continue;
        }
        // The reconciler only looks at the latest execution, so a never-started
        // pending attempt shadowed by the terminal one would never be promoted.
        // Retire it; the replacement below becomes the single live execution.
        // A started non-terminal row is a live worker: leave the item alone.
        let has_started_live: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_executions WHERE work_item_id = ?1
             AND status NOT IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')
             AND started_at IS NOT NULL)",
            [&id],
            |row| row.get(0),
        )?;
        if has_started_live {
            continue;
        }
        conn.execute(
            "UPDATE work_executions SET status = 'cancelled', finished_at = ?2
             WHERE work_item_id = ?1
               AND status NOT IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')",
            params![id, now_string()],
        )?;
        let kind = execution_kind_for_work_item(conn, &id)?;
        let pr_url = if kind == ExecutionKind::RevisionImplementation {
            get_chain_root_task(conn, &id)?.and_then(|root| root.pr_url)
        } else {
            None
        };
        // Preserve the terminal attempt and its bookmarks as recovery
        // provenance. The normal reconciler applies dependency admission
        // and project ordering before promoting this replacement to ready.
        insert_execution(
            conn,
            CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(kind)
                .status(ExecutionStatus::WaitingDependency)
                .maybe_pr_url(pr_url)
                .build(),
        )?;
    }
    if rearmed > 0 {
        tracing::info!(
            rearmed,
            "re-armed work items blocked by a now-repairable recovery failure"
        );
    }
    Ok(rearmed)
}

/// All recovery checks now have an archive-and-start-fresh fallback. Re-arm
/// legacy recovery blockers without touching human decisions or other failures.
pub(crate) fn migrate_fresh_start(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE tasks SET blocked_detail = 'Recovery could not be established'
         WHERE status = 'blocked' AND blocked_reason = 'execution_recovery_failed'
         AND blocked_detail IS NULL AND deleted_at IS NULL",
        [],
    )?;
    migrate(conn, |_| true)?;
    conn.execute(
        "UPDATE work_attention_items SET status = 'resolved', resolved_at = ?1
         WHERE status = 'open' AND kind IN
         ('revision_chain_recovery_blocked', 'execution_bookmark_recovery_retired')",
        [now_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_recovery::execution_bookmark::{
        DIVERGED_MESSAGE, UNRESOLVED_MESSAGE, is_legacy_reconcilable_blocker,
    };

    #[test]
    fn only_legacy_pr_anchor_failures_are_rearmed() {
        for suffix in [
            "does not exist in the shared store; the bound-PR checkout must write it before reconciliation",
            "must resolve to exactly one change; it is conflicted",
        ] {
            assert!(is_legacy_pr_anchor_blocker(&format!(
                "PR head bookmark pr/139 {suffix}"
            )));
            assert!(!is_legacy_pr_anchor_blocker(&format!(
                "PR head bookmark pr/not-a-number {suffix}"
            )));
        }
        assert!(!is_legacy_pr_anchor_blocker(
            "cannot repair pr/139 from GitHub: unavailable"
        ));
        assert!(!is_legacy_pr_anchor_blocker(
            "recovery bookmark boss-recovery/exec_test must resolve to exactly one change"
        ));
    }

    /// Create a chore under a fresh product and park it the way the
    /// coordinator does after a pointer-integrity failure.
    fn insert_blocked(db: &WorkDb, product_id: &str, name: &str, reason: &str, detail: &str) -> String {
        let id = crate::test_support::create_test_chore_manual(db, product_id, name).id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2, blocked_detail = ?3, autostart = 0 WHERE id = ?1",
                params![id, reason, detail],
            )
            .unwrap();
        id
    }

    fn product(db: &WorkDb) -> String {
        crate::test_support::create_test_product_with_repo(db, "rearm", Some("git@example.invalid:foo/bar.git")).id
    }

    fn state(db: &WorkDb, id: &str) -> (String, Option<String>, Option<String>, i64) {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT status, blocked_reason, blocked_detail, autostart FROM tasks WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn rearms_only_items_blocked_by_the_not_descended_message() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = product(&db);
        let stale = format!("{NOT_DESCENDED_MESSAGE} boss-base/exec_18dd050856e97880_290");
        let wedged = insert_blocked(&db, &product, "wedged", "execution_recovery_failed", &stale);
        let others = [
            insert_blocked(
                &db,
                &product,
                "missing pointers",
                "execution_recovery_failed",
                "expected recovery pointer boss-recovery/exec_1 or boss/exec_1 to resolve to exactly one change; both are missing",
            ),
            insert_blocked(
                &db,
                &product,
                "trailing text",
                "execution_recovery_failed",
                &format!("{stale}: something else went wrong"),
            ),
            insert_blocked(&db, &product, "other reason", "worker_failed", &stale),
        ];

        let conn = db.connect().unwrap();
        assert_eq!(migrate(&conn, is_false_not_descended_blocker).unwrap(), 1);
        assert_eq!(
            migrate(&conn, is_false_not_descended_blocker).unwrap(),
            0,
            "a second run is a no-op"
        );
        drop(conn);

        assert_eq!(state(&db, &wedged), ("todo".to_owned(), None, None, 1));
        for id in &others {
            let (status, reason, detail, autostart) = state(&db, id);
            assert_eq!(status, "blocked", "{id}");
            assert!(reason.is_some() && detail.is_some(), "{id}");
            assert_eq!(autostart, 0, "{id}");
        }
    }

    #[test]
    fn schema_43_rearms_every_now_reconcilable_shape_and_nothing_else() {
        let db = WorkDb::open_in_memory().unwrap();
        let product = product(&db);
        let id = "exec_18dd8e49b9602c50_16a";
        let wedged = [
            insert_blocked(
                &db,
                &product,
                "stranded baseline",
                "execution_recovery_failed",
                &format!("{NOT_DESCENDED_MESSAGE} boss-base/{id}"),
            ),
            insert_blocked(
                &db,
                &product,
                "diverged pointers",
                "execution_recovery_failed",
                &format!("preserved pointers boss-recovery/{id} and boss/{id} {DIVERGED_MESSAGE}"),
            ),
            insert_blocked(
                &db,
                &product,
                "missing baseline",
                "execution_recovery_failed",
                &format!("recovery bookmark boss-base/{id} {UNRESOLVED_MESSAGE}; found 0"),
            ),
        ];
        let others = [
            insert_blocked(
                &db,
                &product,
                "missing heads",
                "execution_recovery_failed",
                "expected recovery pointer boss-recovery/exec_1 or boss/exec_1 to resolve to exactly one change; both are missing",
            ),
            insert_blocked(
                &db,
                &product,
                "conflicted baseline",
                "execution_recovery_failed",
                &format!("recovery bookmark boss-base/{id} {UNRESOLVED_MESSAGE}; found 2"),
            ),
            insert_blocked(
                &db,
                &product,
                "precise not-contained report",
                "execution_recovery_failed",
                &format!("preserved work of execution {id} is not contained in PR head pr/1 (abc): …"),
            ),
            insert_blocked(
                &db,
                &product,
                "other reason",
                "worker_failed",
                &format!("{NOT_DESCENDED_MESSAGE} boss-base/{id}"),
            ),
        ];
        let conn = db.connect().unwrap();
        assert_eq!(migrate(&conn, is_legacy_reconcilable_blocker).unwrap(), 3);
        assert_eq!(
            migrate(&conn, is_legacy_reconcilable_blocker).unwrap(),
            0,
            "a second run is a no-op"
        );
        drop(conn);
        for id in &wedged {
            assert_eq!(state(&db, id), ("todo".to_owned(), None, None, 1), "{id}");
        }
        for id in &others {
            let (status, reason, detail, autostart) = state(&db, id);
            assert_eq!(status, "blocked", "{id}");
            assert!(reason.is_some() && detail.is_some(), "{id}");
            assert_eq!(autostart, 0, "{id}");
        }
    }
}
