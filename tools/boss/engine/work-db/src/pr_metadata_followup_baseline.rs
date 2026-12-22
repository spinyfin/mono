//! Origin-PR title/body pinned for a post-merge description follow-up.
//!
//! Verification compares live origin-PR text with this row, never a review-guide
//! source capture or the execution's bound-PR snapshot. The first pin wins.

use super::*;
use boss_protocol::{CREATED_VIA_PR_REVIEW_PREFIX, ExecutionKind, TaskKind};

pub(crate) const MIGRATION_ID: &str = "20261221_2230_pr_metadata_followup_baselines";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pr_metadata_followup_baselines (
            work_item_id TEXT PRIMARY KEY NOT NULL,
            origin_pr_title TEXT NOT NULL,
            origin_pr_body TEXT NOT NULL,
            pinned_at TEXT NOT NULL
         )",
    )?;
    Ok(())
}

/// The single predicate deciding whether a task is a post-merge review
/// follow-up, and if so which class its findings fall in. `None` means the
/// task is not a review follow-up, or its findings are source-only.
/// Feature-flag and execution-kind gating stay with the callers.
pub fn pr_metadata_followup_finding_class(
    task: &boss_protocol::Task,
) -> Option<boss_pr_review::PrMetadataFindingClass> {
    if !task.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX) {
        return None;
    }
    if task.origin_pr_number.is_none() && !matches!(task.kind, TaskKind::Followup) {
        return None;
    }
    match boss_pr_review::classify_description_findings(&task.description) {
        boss_pr_review::PrMetadataFindingClass::CodeOnly => None,
        class => Some(class),
    }
}

/// True when this execution is a description-only post-merge follow-up.
pub(crate) fn is_description_only_pr_metadata_followup(conn: &Connection, execution_id: &str) -> Result<bool> {
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    if !matches!(
        execution.kind,
        ExecutionKind::ChoreImplementation | ExecutionKind::TaskImplementation
    ) {
        return Ok(false);
    }
    let Some(task) = query_task(conn, &execution.work_item_id)? else {
        return Ok(false);
    };
    Ok(matches!(
        pr_metadata_followup_finding_class(&task),
        Some(boss_pr_review::PrMetadataFindingClass::DescriptionOnly)
    ))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Pin the origin PR title/body for this follow-up. A later call does not
    /// overwrite an existing row.
    pub fn pin_pr_metadata_followup_baseline(&self, work_item_id: &str, title: &str, body: &str) -> Result<bool> {
        let conn = self.connect()?;
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO pr_metadata_followup_baselines
             (work_item_id, origin_pr_title, origin_pr_body, pinned_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![work_item_id, title, body, now_string()],
        )?;
        Ok(inserted > 0)
    }

    /// Reviewed origin-PR title and body for this follow-up, if pinned.
    pub fn get_pr_metadata_followup_baseline(&self, work_item_id: &str) -> Result<Option<(String, String)>> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT origin_pr_title, origin_pr_body FROM pr_metadata_followup_baselines
             WHERE work_item_id = ?1",
            params![work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{create_test_chore, create_test_product, open_db};

    #[test]
    fn first_pin_wins() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let item = create_test_chore(&db, product.id, "Follow-up");
        assert!(
            db.pin_pr_metadata_followup_baseline(&item.id, "title-a", "body-a")
                .unwrap()
        );
        assert!(
            !db.pin_pr_metadata_followup_baseline(&item.id, "title-b", "body-b")
                .unwrap()
        );
        assert_eq!(
            db.get_pr_metadata_followup_baseline(&item.id).unwrap(),
            Some(("title-a".into(), "body-a".into()))
        );
    }
}
