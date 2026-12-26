//! DB-layer support for `kind = 'design_postmortem'` tasks — the
//! auto-scheduled task that reviews a project's merged PRs against its
//! design doc once the project's implementation work drains to zero.
//! Completion eligibility and serialized scheduling live in
//! `project_postmortem`; this module provides task queries and insertion.

use super::*;

/// A narrow projection of a project's trigger-count task
/// (`project_task`/`design`/`investigation`) — just the fields
/// `project_postmortem_sweep` needs to decide whether to fire. Deliberately
/// not a full [`Task`]: `WorkDb::list_tasks` — the obvious-looking
/// alternative — runs the shared 32-column base query, which omits
/// `completed_at` entirely (see `mappers::map_task`'s doc comment); every
/// `Task` it returns carries `completed_at: None` regardless of the actual
/// column value. The sweep's cutoff comparison needs the real value, so it
/// gets its own query instead of a wider change to the shared, widely-used
/// `list_tasks`/`map_task` pairing.
#[derive(Debug, Clone)]
pub struct TriggerTaskSnapshot {
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub completed_at: Option<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Every live (non-deleted) trigger-count task
    /// (`project_task`/`design`/`investigation`) for a project, with
    /// `completed_at` populated. See [`TriggerTaskSnapshot`] for why this
    /// is a dedicated query rather than `list_tasks`.
    pub fn list_project_trigger_tasks(&self, product_id: &str, project_id: &str) -> Result<Vec<TriggerTaskSnapshot>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT kind, status, completed_at
             FROM tasks
             WHERE product_id = ?1 AND project_id = ?2
               AND kind IN ('project_task', 'design', 'investigation')
               AND deleted_at IS NULL",
        )?;
        let rows = stmt.query_map(params![product_id, project_id], |row| {
            let kind_raw: String = row.get(0)?;
            let kind = kind_raw.parse::<TaskKind>().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                )
            })?;
            let status_raw: String = row.get(1)?;
            let status = status_raw.parse::<TaskStatus>().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                )
            })?;
            Ok(TriggerTaskSnapshot {
                kind,
                status,
                completed_at: row.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
            })
        })?;
        collect_rows(rows)
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Most recently created `design_postmortem` task for `project_id`
    /// (deleted or not), or `None` if the project has never had one.
    ///
    /// Includes tombstones; they remain the cutoff anchor for automatic
    /// scheduling.
    pub fn last_design_postmortem_for_project(&self, project_id: &str) -> Result<Option<Task>> {
        let conn = self.connect()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM tasks
                 WHERE project_id = ?1 AND kind = 'design_postmortem'
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => query_task(&conn, &id),
            None => Ok(None),
        }
    }

    /// Most recently created *live* (non-deleted) `design_postmortem` task
    /// for `project_id`, or `None` if there isn't one.
    ///
    /// For callers displaying live history.
    pub fn last_live_design_postmortem_for_project(&self, project_id: &str) -> Result<Option<Task>> {
        let conn = self.connect()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM tasks
                 WHERE project_id = ?1 AND kind = 'design_postmortem' AND deleted_at IS NULL
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => query_task(&conn, &id),
            None => Ok(None),
        }
    }

    /// Create the auto-scheduled `design_postmortem` task for a project.
    /// `description` carries the full remit brief (merged-PR list,
    /// instructions) — mirrors how every other `engine_auto` task stamps
    /// its brief onto `description` for the worker prompt's `- details:`
    /// block (see `runner::work_item_details`).
    ///
    /// No `repo_remote_url` override is set, matching the auto-created
    /// `design` seed task: the row inherits the project's design-doc repo
    /// via the same product-level resolution
    /// (`exec_status_helpers::resolve_repo_for_work_item`'s `Design |
    /// DesignPostmortem` arm).
    ///
    /// `effort_level` is stamped explicitly to `Medium` rather than left
    /// `NULL` — see incident postmortem-archived-fanout-2026-07-20: an
    /// unclassified engine-created row silently falls through to
    /// `resolve_spawn_config`'s untagged-row fallback with no visibility
    /// into why. That fallback is `engine_default = "opus"` at
    /// HEAD (never Fable — see `claude.rs`'s `ModelMenu` doc comment), but
    /// an explicit level makes the choice visible on the row itself
    /// (`boss task show`) and stops it drifting with whatever the fallback
    /// happens to be in a future refactor. `Medium` matches the task's
    /// actual shape — reviewing a bounded set of already-merged PRs and
    /// updating one doc, not an open-ended design or large implementation
    /// — and resolves to Sonnet, not Opus.
    pub fn create_design_postmortem(
        &self,
        product_id: &str,
        project_id: &str,
        project_name: &str,
        description: String,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let task = insert_design_postmortem_in_tx(&tx, product_id, project_id, project_name, description)?;
        tx.commit()?;
        Ok(task)
    }
}

pub fn insert_design_postmortem_in_tx(
    conn: &Connection,
    product_id: &str,
    project_id: &str,
    project_name: &str,
    description: String,
) -> Result<Task> {
    let id = next_id("task");
    let now = now_string();
    let name = format!("Design postmortem: {project_name}");
    let short_id = allocate_short_id(conn, product_id)?;
    crate::task_insert::insert_task_row(
        conn,
        &crate::task_insert::TaskInsert::builder()
            .id(&id)
            .product_id(product_id)
            .project_id(project_id)
            .kind("design_postmortem")
            .name(&name)
            .description(description)
            .created_at(&now)
            .created_via(CREATED_VIA_ENGINE_AUTO)
            .short_id(short_id)
            .effort_level(EffortLevel::Medium.as_str())
            .trigger(boss_protocol::CreationTrigger::DesignPostmortem {
                project_id: project_id.to_owned(),
            })
            .build(),
        crate::task_status_audit::WriteAttribution {
            actor: "engine",
            provenance: None,
        },
        "insert_design_postmortem_in_tx",
    )?;
    query_task(conn, &id)?.with_context(|| format!("missing design postmortem task after insert: {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_test_product_named, open_db};

    #[test]
    fn create_design_postmortem_inserts_project_scoped_task() {
        let (_dir, db) = open_db();
        let product = create_test_product_named(&db, "Boss");
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("Alpha")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();

        let task = db
            .create_design_postmortem(&product.id, &project.id, &project.name, "review these PRs".to_owned())
            .unwrap();

        assert_eq!(task.kind, TaskKind::DesignPostmortem);
        assert_eq!(task.project_id.as_deref(), Some(project.id.as_str()));
        assert_eq!(task.status, TaskStatus::Todo);
        assert!(task.autostart);
        assert_eq!(task.description, "review these PRs");
        assert_eq!(task.created_via, CREATED_VIA_ENGINE_AUTO);
        assert_eq!(
            task.effort_level,
            Some(EffortLevel::Medium),
            "must be classified at creation, not left null to fall through to whatever the \
             untagged-row model fallback happens to be — incident postmortem-archived-fanout-2026-07-20"
        );
    }

    #[test]
    fn last_design_postmortem_for_project_returns_most_recent() {
        let (_dir, db) = open_db();
        let product = create_test_product_named(&db, "Boss");
        let project = db
            .create_project(
                CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("Alpha")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();

        assert!(db.last_design_postmortem_for_project(&project.id).unwrap().is_none());

        let first = db
            .create_design_postmortem(&product.id, &project.id, &project.name, "first".to_owned())
            .unwrap();
        let found = db.last_design_postmortem_for_project(&project.id).unwrap().unwrap();
        assert_eq!(found.id, first.id);

        let second = db
            .create_design_postmortem(&product.id, &project.id, &project.name, "second".to_owned())
            .unwrap();
        let found = db.last_design_postmortem_for_project(&project.id).unwrap().unwrap();
        assert_eq!(found.id, second.id, "must return the most recently created postmortem");
    }
}
