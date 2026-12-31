//! Batched reads of who was behind a page of Activity rows: a fixed number of
//! queries per page, never one per entry.

use anyhow::Result;
use boss_engine_storage_values::work_item_history::{
    ActivityActorFacts, ActivityCoordinatorCreation, ActivityFeedSnapshot, ActivityPrRun, ActivityReviewRun,
    ActivityRunRecord, HistoryAuditRow, START_EXECUTION_RUN_BASIS,
};
use boss_protocol::ActivityActorRun;
use rusqlite::{Connection, Row, params};
use serde_json::Value;

use crate::WorkDb;

/// Execution kinds that change a pull request, as opposed to reading it.
const AUTHORING_KINDS: &str = "'chore_implementation', 'task_implementation', 'investigation_implementation', \
     'revision_implementation', 'ci_remediation', 'conflict_resolution', 'product_design', 'project_design'";

impl WorkDb {
    /// The recorded runs and creators behind the rows of `snapshot`.
    pub fn activity_actor_facts(&self, snapshot: &ActivityFeedSnapshot) -> Result<ActivityActorFacts> {
        let conn = self.connect()?;
        let rows: Vec<&HistoryAuditRow> = snapshot.context_rows.iter().chain(&snapshot.rows).collect();
        let started_items = json_set(
            rows.iter()
                .filter(|row| row.property == "status" && row.basis == START_EXECUTION_RUN_BASIS)
                .map(|row| row.work_item_id.clone()),
        );
        let pr_urls = json_set(
            rows.iter()
                .filter(|row| {
                    matches!(
                        row.property.as_str(),
                        "pr_url" | "pr_draft_created" | "pr_draft_published"
                    )
                })
                .filter_map(|row| row.new_value.clone()),
        );
        let batch_ids = json_set(
            rows.iter()
                .filter(|row| row.property == boss_activity_ledger::REVIEW_BATCH_PROPERTY)
                .filter_map(|row| batch_id(row)),
        );
        let created_items = json_set(
            rows.iter()
                .filter(|row| row.property == "status" && row.old_value.is_none())
                .map(|row| row.work_item_id.clone()),
        );
        Ok(ActivityActorFacts {
            started_runs: started_runs(&conn, &started_items)?,
            pr_runs: pr_runs(&conn, &pr_urls)?,
            review_runs: review_runs(&conn, &batch_ids)?,
            coordinator_created: coordinator_created(&conn, &created_items)?,
        })
    }
}

fn batch_id(row: &HistoryAuditRow) -> Option<String> {
    let detail: Value = serde_json::from_str(row.detail.as_deref()?).ok()?;
    detail.get("batch_id")?.as_str().map(str::to_owned)
}

/// The distinct values as a JSON array, bound once and read with `json_each`.
fn json_set(values: impl Iterator<Item = String>) -> String {
    let set: std::collections::BTreeSet<String> = values.collect();
    Value::from_iter(set).to_string()
}

/// Reads the run columns every query here selects first.
fn run_record(row: &Row<'_>) -> rusqlite::Result<ActivityRunRecord> {
    Ok(ActivityRunRecord {
        persona: row.get(0)?,
        agent_type: row.get(1)?,
        created_at: row.get(2)?,
        source: ActivityActorRun {
            work_item_id: row.get(3)?,
            execution_id: row.get(4)?,
            run_id: row.get(5)?,
        },
    })
}

fn started_runs(conn: &Connection, work_item_ids: &str) -> Result<Vec<ActivityRunRecord>> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.persona, e.driver, CAST(r.created_at AS INTEGER), e.work_item_id, e.id, r.id
         FROM work_executions e
         JOIN work_runs r ON r.execution_id = e.id
         WHERE e.work_item_id IN (SELECT value FROM json_each(?1))
           AND e.kind NOT IN ('pr_review', 'pr_review_guide', 'answer_agent')
           AND r.persona IS NOT NULL",
    )?;
    let runs = stmt
        .query_map(params![work_item_ids], run_record)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(runs)
}

fn pr_runs(conn: &Connection, pr_urls: &str) -> Result<Vec<ActivityPrRun>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT r.persona, e.driver, CAST(r.created_at AS INTEGER), e.work_item_id, e.id, r.id, e.pr_url
         FROM work_executions e
         JOIN work_runs r ON r.execution_id = e.id
         WHERE e.pr_url IN (SELECT value FROM json_each(?1))
           AND e.kind IN ({AUTHORING_KINDS})
           AND r.persona IS NOT NULL
         ORDER BY CAST(r.created_at AS INTEGER), r.rowid"
    ))?;
    let runs = stmt
        .query_map(params![pr_urls], |row| {
            Ok(ActivityPrRun {
                run: run_record(row)?,
                pr_url: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(runs)
}

/// One run per batch role: the newest run of the newest attempt.
fn review_runs(conn: &Connection, batch_ids: &str) -> Result<Vec<ActivityReviewRun>> {
    let mut stmt = conn.prepare_cached(
        "SELECT r.persona, e.driver, CAST(r.created_at AS INTEGER), e.work_item_id, e.id, r.id,
                m.batch_id, m.role, m.status = 'reported'
         FROM pr_review_batch_members m
         JOIN work_executions e ON e.id = m.execution_id
         JOIN work_runs r ON r.execution_id = e.id
         WHERE m.batch_id IN (SELECT value FROM json_each(?1))
           AND r.persona IS NOT NULL
         ORDER BY m.batch_id, m.role, m.attempt DESC, CAST(r.created_at AS INTEGER) DESC, r.rowid DESC",
    )?;
    let mut runs = stmt
        .query_map(params![batch_ids], |row| {
            Ok(ActivityReviewRun {
                run: run_record(row)?,
                batch_id: row.get(6)?,
                role: row.get(7)?,
                reported: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    runs.dedup_by(|later, first| later.batch_id == first.batch_id && later.role == first.role);
    Ok(runs)
}

/// The background coordinator is the recorded creator, or the item carries
/// one of the stamps only it writes (the rule the work-item origin uses). The
/// chat coordinator likewise: it is the recorded creator, or the creation
/// carries its generation.
fn coordinator_created(conn: &Connection, work_item_ids: &str) -> Result<Vec<ActivityCoordinatorCreation>> {
    let mut stmt = conn.prepare_cached(
        "WITH creation AS (
             SELECT work_item_id, creator_actor, created_via, coordinator_generation_id,
                    (creator_actor = ?3
                     OR created_via IN (?5, ?6)
                     OR instr(created_via, ?7) = 1
                     OR instr(created_via, ?8) = 1) AS background
             FROM work_item_creation_provenance
             WHERE work_item_id IN (SELECT value FROM json_each(?1))
         )
         SELECT work_item_id, background FROM creation
         WHERE background
            OR (created_via != ?2
                AND (creator_actor = ?4 OR COALESCE(coordinator_generation_id, '') != ''))",
    )?;
    let creations = stmt
        .query_map(
            params![
                work_item_ids,
                boss_protocol::CREATED_VIA_ENGINE_AUTO,
                boss_protocol::StatusActor::BgCoordinator.as_str(),
                boss_protocol::LAST_STATUS_ACTOR_BOSS,
                boss_protocol::CREATED_VIA_BG_COORDINATOR,
                boss_protocol::CREATED_VIA_BG_COORDINATOR_BOSS_BUG,
                boss_protocol::CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX,
                boss_protocol::CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX,
            ],
            |row| {
                Ok(ActivityCoordinatorCreation {
                    work_item_id: row.get(0)?,
                    background: row.get(1)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(creations)
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};

    #[test]
    fn facts_come_from_the_recorded_runs_and_creator() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Activity");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        db.start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        let persona: String = {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_item_creation_provenance SET creator_actor = 'boss' WHERE work_item_id = ?1",
                params![chore.id],
            )
            .unwrap();
            conn.query_row(
                "SELECT persona FROM work_runs WHERE execution_id = ?1",
                params![execution.id],
                |row| row.get(0),
            )
            .unwrap()
        };

        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = db.activity_actor_facts(&snapshot).unwrap();

        let [created] = facts.coordinator_created.as_slice() else {
            panic!("one coordinator creation, got {:?}", facts.coordinator_created);
        };
        assert_eq!((&created.work_item_id, created.background), (&chore.id, false));
        let [started] = facts.started_runs.as_slice() else {
            panic!("one started run, got {:?}", facts.started_runs);
        };
        assert_eq!(started.source.work_item_id, chore.id);
        assert_eq!(started.source.execution_id, execution.id);
        assert_eq!(started.persona, persona);

        // A follow-up the background coordinator accepted is its filing even
        // when another actor wrote the row.
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_item_creation_provenance SET creator_actor = 'engine', created_via = ?2
                 WHERE work_item_id = ?1",
                params![
                    chore.id,
                    format!("{}prp_1", boss_protocol::CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX)
                ],
            )
            .unwrap();
        let facts = db.activity_actor_facts(&snapshot).unwrap();
        assert!(matches!(facts.coordinator_created.as_slice(), [created] if created.background));
    }
}
