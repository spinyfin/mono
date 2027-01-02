//! Durable progress before a CI-rebase request can create a queue submission.
//! This record grants no merge permission; the existing executor owns arming.
use crate::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergePreparationFailure {
    BaseUpdate,
    HeadWait,
    Arming,
    Signoff,
    Conflict,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergePreparation {
    pub attempt_id: String,
    pub failure: Option<MergePreparationFailure>,
    pub detail: String,
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_preparations (
            work_item_id TEXT PRIMARY KEY REFERENCES tasks(id),
            pr_url TEXT NOT NULL,
            attempt_json TEXT NOT NULL
        );",
    )?;
    Ok(())
}

pub(crate) fn load_on(conn: &Connection, root_ids: &[String]) -> Result<HashMap<String, MergePreparation>> {
    let ids = serde_json::to_string(root_ids)?;
    let mut stmt = conn.prepare(
        "SELECT p.work_item_id, p.attempt_json FROM merge_preparations p
         JOIN tasks t ON t.id = p.work_item_id AND t.pr_url = p.pr_url
         WHERE p.work_item_id IN (SELECT value FROM json_each(?1))
           AND json_extract(p.attempt_json, '$.label_only') IS NULL",
    )?;
    let mut preparations = HashMap::new();
    for row in stmt.query_map([ids], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))? {
        let (id, json) = row?;
        preparations.insert(id, serde_json::from_str(&json)?);
    }
    Ok(preparations)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Read the preparation bound to the item's current PR.
    pub fn merge_preparation(&self, work_item_id: &str) -> Result<Option<MergePreparation>> {
        Ok(load_on(&*self.connect()?, &[work_item_id.to_owned()])?.remove(work_item_id))
    }

    /// Persist progress before acknowledging a request. A fresh id separates a
    /// retry from the previous dropped-out request on every connected device.
    pub fn begin_merge_preparation(&self, work_item_id: &str, pr_url: &str, detail: &str) -> Result<bool> {
        let preparation = MergePreparation {
            attempt_id: next_id("mp"),
            failure: None,
            detail: detail.to_owned(),
        };
        let changed = self.connect()?.execute(
            "INSERT INTO merge_preparations(work_item_id, pr_url, attempt_json) VALUES (?1, ?2, ?3)
             ON CONFLICT(work_item_id) DO UPDATE SET pr_url = excluded.pr_url, attempt_json = excluded.attempt_json
             WHERE merge_preparations.pr_url != excluded.pr_url OR json_extract(merge_preparations.attempt_json, '$.failure') IS NOT NULL
                OR json_extract(merge_preparations.attempt_json, '$.label_only') IS NOT NULL",
            params![work_item_id, pr_url, serde_json::to_string(&preparation)?],
        )?;
        Ok(changed > 0)
    }

    /// Record an in-flight request that only the merge-priority label counts.
    /// It is hidden from merge state and admission, and ends through the same
    /// finish and fail calls as a visible preparation. A running visible
    /// preparation for this PR is left as it is.
    pub fn begin_label_only_merge_preparation(&self, work_item_id: &str, pr_url: &str, detail: &str) -> Result<()> {
        let preparation = MergePreparation {
            attempt_id: next_id("mp"),
            failure: None,
            detail: detail.to_owned(),
        };
        self.connect()?.execute(
            "INSERT INTO merge_preparations(work_item_id, pr_url, attempt_json)
             VALUES (?1, ?2, json_set(?3, '$.label_only', json('true')))
             ON CONFLICT(work_item_id) DO UPDATE SET pr_url = excluded.pr_url, attempt_json = excluded.attempt_json
             WHERE merge_preparations.pr_url != excluded.pr_url OR json_extract(merge_preparations.attempt_json, '$.failure') IS NOT NULL",
            params![work_item_id, pr_url, serde_json::to_string(&preparation)?],
        )?;
        Ok(())
    }

    /// End only a preparation that has not already handed off to queue state.
    pub fn fail_merge_preparation(
        &self,
        work_item_id: &str,
        pr_url: &str,
        reason: MergePreparationFailure,
        detail: &str,
    ) -> Result<()> {
        self.connect()?.execute(
            "UPDATE merge_preparations SET attempt_json = json_set(attempt_json, '$.failure', json(?3), '$.detail', ?4)
             WHERE work_item_id = ?1 AND pr_url = ?2 AND json_extract(attempt_json, '$.failure') IS NULL",
            params![work_item_id, pr_url, serde_json::to_string(&reason)?, detail],
        )?;
        Ok(())
    }

    /// Queue/repair state now owns progress for this request.
    pub fn finish_merge_preparation(&self, work_item_id: &str, pr_url: &str) -> Result<()> {
        self.connect()?.execute(
            "DELETE FROM merge_preparations WHERE work_item_id = ?1 AND pr_url = ?2",
            params![work_item_id, pr_url],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_and_restart_preserve_an_ended_attempt_and_allow_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore_manual(&db, product.id, "Prepare merge");
        let pr = "https://github.com/example/repo/pull/1";
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr.into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute_batch(
                "DROP TABLE merge_preparations;
             DELETE FROM schema_migrations WHERE id = '20261228_2240_ci_merge_preparation';",
            )
            .unwrap();
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        assert!(
            db.begin_merge_preparation(&task.id, pr, "Updating the branch.")
                .unwrap()
        );
        let load = |db: &WorkDb| {
            load_on(&db.connect().unwrap(), std::slice::from_ref(&task.id))
                .unwrap()
                .remove(&task.id)
                .unwrap()
        };
        let running = load(&db);
        assert_eq!(running.failure, None);
        assert!(!db.begin_merge_preparation(&task.id, pr, "Second click").unwrap());
        assert_eq!(load(&db), running);
        drop(db);
        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        db.reconcile_stale_ci_merge_rebase_progress().unwrap();
        let ended = load(&db);
        assert_eq!(ended.attempt_id, running.attempt_id);
        assert_eq!(ended.failure, Some(MergePreparationFailure::BaseUpdate));
        assert!(ended.detail.contains("restarted"));
        assert!(db.begin_merge_preparation(&task.id, pr, "Retrying update.").unwrap());
        assert_ne!(load(&db).attempt_id, ended.attempt_id);
        db.finish_merge_preparation(&task.id, pr).unwrap();
        assert!(load_on(&db.connect().unwrap(), &[task.id]).unwrap().is_empty());
    }
}
