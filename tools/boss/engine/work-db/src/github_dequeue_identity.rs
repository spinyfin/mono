//! Bind queue failure evidence to the PR head that actually left the queue.
use rusqlite::Connection;

use crate::Result;

pub(crate) const MIGRATION_ID: &str = "20261204_0007_github_dequeue_identity";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_head_sha")? {
        return Ok(());
    }
    conn.execute_batch(
        "ALTER TABLE tasks ADD COLUMN github_dequeue_head_sha TEXT;
         UPDATE tasks SET github_dequeue_head_sha = (
             SELECT mi.approved_head_sha
             FROM merge_intents mi
             WHERE mi.work_item_id = tasks.id AND mi.pr_url = tasks.github_dequeue_pr_url
               AND mi.last_dequeue_at = tasks.github_dequeue_at
               AND mi.automatic_merges = 0
             ORDER BY mi.rowid DESC LIMIT 1
         ) WHERE github_dequeue_reason IS NOT NULL;",
    )?;
    Ok(())
}

impl crate::WorkDb {
    /// Enrich a previously stored event on replay without reviving a cleared
    /// departure or attributing it to a later merge attempt.
    pub fn reconcile_github_dequeue_head(
        &self,
        work_item_id: &str,
        pr_url: &str,
        event_created_at: i64,
        head_sha: &str,
    ) -> Result<()> {
        self.connect()?.execute(
            "UPDATE tasks SET github_dequeue_head_sha = ?4
             WHERE id = ?1 AND github_dequeue_pr_url = ?2 AND github_dequeue_at = ?3
               AND github_dequeue_head_sha IS NOT ?4",
            rusqlite::params![work_item_id, pr_url, event_created_at, head_sha],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{create_test_chore_manual, create_test_product_named};
    use crate::{WorkDb, WorkItemPatch};

    #[test]
    fn upgrade_recovers_head_only_from_the_matching_merge_attempt() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (id TEXT, github_dequeue_pr_url TEXT, github_dequeue_at INTEGER, github_dequeue_reason TEXT);
             CREATE TABLE merge_intents (work_item_id TEXT, pr_url TEXT, last_dequeue_at INTEGER, approved_head_sha TEXT, automatic_merges INTEGER);
             INSERT INTO tasks VALUES ('item', 'pr', 100, 'failed_checks');
             INSERT INTO merge_intents VALUES ('item', 'pr', 100, 'old', 0);
             INSERT INTO merge_intents VALUES ('item', 'pr', 200, 'new', 0);",
        ).unwrap();
        super::migrate(&conn).unwrap();
        let head: String = conn
            .query_row("SELECT github_dequeue_head_sha FROM tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(head, "old");
    }

    #[test]
    fn queue_failure_is_bound_to_its_head_and_attempt() {
        let db = WorkDb::open(":memory:".into()).unwrap();
        let product = create_test_product_named(&db, "CI identity");
        let task = create_test_chore_manual(&db, product.id.clone(), "Recovered CI");
        let pr = "https://github.com/example/repo/pull/42";
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'old', ci_required_state = 'success' WHERE id = ?1",
                [&task.id],
            )
            .unwrap();
        let state = || {
            db.get_work_tree(&product.id)
                .unwrap()
                .chores
                .into_iter()
                .find(|t| t.id == task.id)
                .unwrap()
                .merge_blocking_state
        };
        db.record_merge_intent(&task.id, pr, Some("old")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = '1' WHERE work_item_id = ?1",
                [&task.id],
            )
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 100, Some("old"))
            .unwrap();
        assert_eq!(
            state().unwrap().kind,
            "queue_rejected_ci",
            "green PR checks do not erase same-head queue failure"
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = 'new', ci_required_state = 'success' WHERE id = ?1",
                [&task.id],
            )
            .unwrap();
        assert!(state().is_none(), "a newer green head supersedes the queue failure");
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 100, Some("old"))
            .unwrap();
        assert!(
            state().is_none(),
            "timeline replay cannot assign an old failure to the new head"
        );
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 200, Some("new"))
            .unwrap();
        assert_eq!(state().unwrap().kind, "queue_rejected_ci");
        db.reconcile_github_dequeue_head(&task.id, pr, 100, "old").unwrap();
        assert_eq!(
            state().unwrap().kind,
            "queue_rejected_ci",
            "older attempt cannot overwrite new evidence"
        );
        db.record_merge_intent(&task.id, pr, Some("new")).unwrap();
        assert!(
            state().is_none(),
            "a new merge attempt clears the old rejection even on the same head"
        );
        db.reconcile_github_dequeue_head(&task.id, pr, 200, "new").unwrap();
        assert!(state().is_none(), "replay does not revive a cleared departure");
        // A human revision can end the standing request while the timeline
        // still contains its old dequeue. Legacy rows learn the exact head
        // from replay rather than guessing from today's successful checks.
        db.connect()
            .unwrap()
            .execute("DELETE FROM merge_intents WHERE work_item_id = ?1", [&task.id])
            .unwrap();
        db.note_merge_intent_left_queue_at_head(&task.id, pr, "failed_checks", 100, None)
            .unwrap();
        assert_eq!(
            state().unwrap().kind,
            "queue_rejected_ci",
            "unknown identity is not evidence of recovery"
        );
        db.reconcile_github_dequeue_head(&task.id, pr, 100, "old").unwrap();
        assert!(
            state().is_none(),
            "ended automatic repair does not override a newer green head"
        );
    }
}
