//! Durable tracking for the GitHub PR label that signals an active merge request
//! to CI so builds for that PR run at merge-queue priority.
//!
//! `desired` is derived directly from `merge_intents` (active non-automatic
//! requests) and in-flight `merge_preparations` (so a CI-blocked rebase gets
//! labeled before it pushes). This table records which PRs the engine has
//! started or confirmed adding the label to, so a failed call, a crash mid-POST,
//! or an ending triggered on `tasks` (delete, park, rebind, move out of review)
//! can always be cleaned up after restart.

use crate::*;

pub const MIGRATION_ID: &str = "20270102_0046_merge_priority_labels";

/// State written *before* calling GitHub `POST .../labels`, so a crash before
/// the response still gets reconciled (and removed once the request ends).
pub const MERGE_PRIORITY_LABEL_ADDING: &str = "adding";

/// State written after GitHub confirms the label is present on the PR.
pub const MERGE_PRIORITY_LABEL_PRESENT: &str = "present";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePriorityLabelRecord {
    pub pr_url: String,
    pub state: String,
    pub last_attempt_at: i64,
    pub last_error: Option<String>,
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_priority_labels (
            pr_url TEXT PRIMARY KEY NOT NULL,
            state TEXT NOT NULL,
            last_attempt_at INTEGER NOT NULL DEFAULT 0,
            last_error TEXT
        );",
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// PR URLs that currently should carry the merge-requested label: every
    /// non-deleted, non-parked task with an active non-automatic `merge_intent`
    /// or an in-flight `merge_preparation` bound to its current PR.
    pub fn merge_priority_label_desired_prs(&self) -> Result<Vec<String>> {
        self.query_vec(
            "SELECT DISTINCT pr_url FROM (
                 SELECT mi.pr_url AS pr_url
                 FROM merge_intents mi
                 JOIN tasks t ON t.id = mi.work_item_id
                 WHERE mi.status = 'active'
                   AND mi.origin != ?1
                   AND t.deleted_at IS NULL
                   AND t.parked_at IS NULL
                   AND t.pr_url = mi.pr_url
                   AND NULLIF(TRIM(mi.pr_url), '') IS NOT NULL
                 UNION
                 SELECT p.pr_url AS pr_url
                 FROM merge_preparations p
                 JOIN tasks t ON t.id = p.work_item_id
                 WHERE json_extract(p.attempt_json, '$.failure') IS NULL
                   AND t.deleted_at IS NULL
                   AND t.parked_at IS NULL
                   AND t.pr_url = p.pr_url
                   AND NULLIF(TRIM(p.pr_url), '') IS NOT NULL
             )
             ORDER BY pr_url ASC",
            params![crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC],
            |row| row.get(0),
        )
    }

    /// Whether `pr_url` currently should carry the merge-requested label.
    pub fn merge_priority_label_is_desired(&self, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        let desired: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1
                 FROM merge_intents mi
                 JOIN tasks t ON t.id = mi.work_item_id
                 WHERE mi.pr_url = ?1
                   AND mi.status = 'active'
                   AND mi.origin != ?2
                   AND t.deleted_at IS NULL
                   AND t.parked_at IS NULL
                   AND t.pr_url = mi.pr_url
                 UNION ALL
                 SELECT 1
                 FROM merge_preparations p
                 JOIN tasks t ON t.id = p.work_item_id
                 WHERE p.pr_url = ?1
                   AND json_extract(p.attempt_json, '$.failure') IS NULL
                   AND t.deleted_at IS NULL
                   AND t.parked_at IS NULL
                   AND t.pr_url = p.pr_url
             )",
            params![pr_url, crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC],
            |row| row.get(0),
        )?;
        Ok(desired)
    }

    /// All PRs currently tracked in `merge_priority_labels`.
    pub fn merge_priority_label_tracked(&self) -> Result<Vec<MergePriorityLabelRecord>> {
        self.scoped_merge_priority_label_tracked("merge-requested")
    }

    pub fn scoped_merge_priority_label_tracked(&self, label: &str) -> Result<Vec<MergePriorityLabelRecord>> {
        self.query_vec(
            "SELECT pr_url, state, last_attempt_at, last_error
             FROM pr_priority_labels WHERE label = ?1
             ORDER BY pr_url ASC",
            [label],
            |row| {
                Ok(MergePriorityLabelRecord {
                    pr_url: row.get(0)?,
                    state: row.get(1)?,
                    last_attempt_at: row.get(2)?,
                    last_error: row.get(3)?,
                })
            },
        )
    }

    /// Look up one tracked PR record.
    pub fn merge_priority_label_record(&self, pr_url: &str) -> Result<Option<MergePriorityLabelRecord>> {
        self.scoped_merge_priority_label_record("merge-requested", pr_url)
    }

    pub fn scoped_merge_priority_label_record(
        &self,
        label: &str,
        pr_url: &str,
    ) -> Result<Option<MergePriorityLabelRecord>> {
        self.query_opt(
            "SELECT pr_url, state, last_attempt_at, last_error
             FROM pr_priority_labels
             WHERE pr_url = ?1 AND label = ?2",
            params![pr_url, label],
            |row| {
                Ok(MergePriorityLabelRecord {
                    pr_url: row.get(0)?,
                    state: row.get(1)?,
                    last_attempt_at: row.get(2)?,
                    last_error: row.get(3)?,
                })
            },
        )
    }

    /// Record that we are about to send `POST .../labels` for `pr_url`.
    pub fn mark_merge_priority_label_adding(&self, pr_url: &str, now_epoch_s: i64) -> Result<()> {
        self.scoped_mark_merge_priority_label_adding("merge-requested", pr_url, now_epoch_s)
    }

    pub fn scoped_mark_merge_priority_label_adding(&self, label: &str, pr_url: &str, now_epoch_s: i64) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO pr_priority_labels (pr_url, state, last_attempt_at, last_error, label)
             VALUES (?1, ?2, ?3, NULL, ?4)
             ON CONFLICT(pr_url, label) DO UPDATE SET
                 state = excluded.state,
                 last_attempt_at = excluded.last_attempt_at",
            params![pr_url, MERGE_PRIORITY_LABEL_ADDING, now_epoch_s, label],
        )?;
        Ok(())
    }

    /// Confirm that GitHub has the label on `pr_url`.
    pub fn mark_merge_priority_label_present(&self, pr_url: &str, now_epoch_s: i64) -> Result<()> {
        self.scoped_mark_merge_priority_label_present("merge-requested", pr_url, now_epoch_s)
    }

    pub fn scoped_mark_merge_priority_label_present(&self, label: &str, pr_url: &str, now_epoch_s: i64) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO pr_priority_labels (pr_url, state, last_attempt_at, last_error, label)
             VALUES (?1, ?2, ?3, NULL, ?4)
             ON CONFLICT(pr_url, label) DO UPDATE SET
                 state = excluded.state,
                 last_attempt_at = excluded.last_attempt_at,
                 last_error = NULL",
            params![pr_url, MERGE_PRIORITY_LABEL_PRESENT, now_epoch_s, label],
        )?;
        Ok(())
    }

    /// Record a failed add or remove attempt without dropping the tracked row
    /// or downgrading a `present` row.
    pub fn record_merge_priority_label_error(&self, pr_url: &str, now_epoch_s: i64, error: &str) -> Result<()> {
        self.scoped_record_merge_priority_label_error("merge-requested", pr_url, now_epoch_s, error)
    }

    pub fn scoped_record_merge_priority_label_error(
        &self,
        label: &str,
        pr_url: &str,
        now_epoch_s: i64,
        error: &str,
    ) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO pr_priority_labels (pr_url, state, last_attempt_at, last_error, label)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(pr_url, label) DO UPDATE SET
                 last_attempt_at = excluded.last_attempt_at,
                 last_error = excluded.last_error",
            params![pr_url, MERGE_PRIORITY_LABEL_ADDING, now_epoch_s, error, label],
        )?;
        Ok(())
    }

    /// Stop tracking `pr_url` once GitHub confirms the label is absent.
    pub fn clear_merge_priority_label(&self, pr_url: &str) -> Result<()> {
        self.scoped_clear_merge_priority_label("merge-requested", pr_url)
    }

    pub fn scoped_clear_merge_priority_label(&self, label: &str, pr_url: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM pr_priority_labels WHERE pr_url = ?1 AND label = ?2",
            params![pr_url, label],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_review_chore(db: &WorkDb, title: &str, pr_url: &str) -> String {
        let product = crate::test_support::create_test_product(db);
        let task = crate::test_support::create_test_chore_manual(db, product.id, title);
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        task.id
    }

    #[test]
    fn upgrade_and_desired_state_track_intents_and_preparations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        db.connect()
            .unwrap()
            .execute_batch(&format!(
                "DROP TABLE merge_priority_labels;
                 DELETE FROM schema_migrations WHERE id = '{MIGRATION_ID}';"
            ))
            .unwrap();
        drop(db);

        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let pr_intent = "https://github.com/example/repo/pull/1";
        let pr_prep = "https://github.com/example/repo/pull/2";
        let pr_auto = "https://github.com/example/repo/pull/3";

        let intent_task = seed_review_chore(&db, "Intent PR", pr_intent);
        let prep_task = seed_review_chore(&db, "Prep PR", pr_prep);
        let auto_task = seed_review_chore(&db, "Auto PR", pr_auto);

        db.record_merge_intent(&intent_task, pr_intent, Some("sha1")).unwrap();
        db.begin_merge_preparation(&prep_task, pr_prep, "Updating branch.")
            .unwrap();
        db.record_merge_intent(&auto_task, pr_auto, Some("sha3")).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET origin = 'automatic' WHERE work_item_id = ?1",
                [&auto_task],
            )
            .unwrap();

        assert_eq!(
            db.merge_priority_label_desired_prs().unwrap(),
            vec![pr_intent.to_owned(), pr_prep.to_owned()]
        );
        assert!(db.merge_priority_label_is_desired(pr_intent).unwrap());
        assert!(db.merge_priority_label_is_desired(pr_prep).unwrap());
        assert!(!db.merge_priority_label_is_desired(pr_auto).unwrap());

        // Ending the preparation removes it from desired.
        db.fail_merge_preparation(&prep_task, pr_prep, MergePreparationFailure::BaseUpdate, "failed")
            .unwrap();
        assert!(!db.merge_priority_label_is_desired(pr_prep).unwrap());

        // Tracking persists across reopen and preserves state on error.
        db.mark_merge_priority_label_adding(pr_intent, 100).unwrap();
        db.mark_merge_priority_label_present(pr_intent, 105).unwrap();
        db.record_merge_priority_label_error(pr_intent, 110, "timeout").unwrap();
        drop(db);

        let reopened = crate::test_support::open_with_cached_schema(path).unwrap();
        let rec = reopened.merge_priority_label_record(pr_intent).unwrap().unwrap();
        assert_eq!(rec.state, MERGE_PRIORITY_LABEL_PRESENT);
        assert_eq!(rec.last_attempt_at, 110);
        assert_eq!(rec.last_error.as_deref(), Some("timeout"));

        // Moving the card out of review ends the intent and clears desired.
        reopened
            .update_work_item(
                &intent_task,
                WorkItemPatch {
                    status: Some("done".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!reopened.merge_priority_label_is_desired(pr_intent).unwrap());
        reopened.clear_merge_priority_label(pr_intent).unwrap();
        assert!(reopened.merge_priority_label_tracked().unwrap().is_empty());
    }
}
