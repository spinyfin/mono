//! Batched reads of who was behind a page of Activity rows: a fixed number of
//! queries per page, never one per entry.

use std::collections::HashSet;

use anyhow::Result;
use boss_engine_storage_values::work_item_history::{
    ActivityActorFacts, ActivityCoordinatorCreation, ActivityCoordinatorStart, ActivityFeedSnapshot, ActivityPrRun,
    ActivityReviewRun, ActivityRunRecord, HistoryAuditRow, START_EXECUTION_RUN_BASIS,
};
use boss_protocol::{ActivityActorRun, StatusActor};
use rusqlite::{Connection, Row, params};
use serde_json::Value;

use crate::WorkDb;

/// Execution kinds that change a pull request, as opposed to reading it.
const AUTHORING_KINDS: &str = "'chore_implementation', 'task_implementation', 'investigation_implementation', \
     'revision_implementation', 'ci_remediation', 'conflict_resolution', 'product_design', 'project_design'";

/// A run that reached a worker: live, or cancelled only after launch evidence
/// was written. `run` is the alias of the `work_runs` row; the query must join
/// `work_executions` as `e`.
fn run_reached_worker(run: &str) -> String {
    format!(
        "({run}.status != 'cancelled' OR EXISTS (
            SELECT 1 FROM worker_launch_evidence le
            WHERE le.execution_id = e.id
              AND (le.run_id = {run}.id OR le.run_id IS NULL)
        ))"
    )
}

/// A run closed by `defer_provider_launch` before it reached a worker.
fn run_cancelled_before_launch(run: &str) -> String {
    format!(
        "({run}.status = 'cancelled' AND NOT EXISTS (
            SELECT 1 FROM worker_launch_evidence le
            WHERE le.execution_id = e.id
              AND (le.run_id = {run}.id OR le.run_id IS NULL)
        ))"
    )
}

impl WorkDb {
    /// The recorded runs and creators behind the feed events named by
    /// `ledger_ids` (the page's `ledger_id` values), not the whole loaded
    /// history snapshot.
    pub fn activity_actor_facts(
        &self,
        snapshot: &ActivityFeedSnapshot,
        ledger_ids: &[i64],
    ) -> Result<ActivityActorFacts> {
        let conn = self.connect()?;
        let wanted: HashSet<i64> = ledger_ids.iter().copied().collect();
        let rows: Vec<&HistoryAuditRow> = snapshot
            .context_rows
            .iter()
            .chain(&snapshot.rows)
            .filter(|row| wanted.contains(&row.id))
            .collect();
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
        let family_ids = json_set(snapshot.tasks.iter().map(|task| task.id.clone()));
        Ok(ActivityActorFacts {
            started_runs: started_runs(&conn, &started_items)?,
            pr_runs: pr_runs(&conn, &family_ids, &pr_urls)?,
            review_runs: review_runs(&conn, &batch_ids)?,
            coordinator_created: coordinator_created(&conn, &created_items)?,
            coordinator_started: coordinator_started(&conn, &started_items)?,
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
    let created_at = row.get(2)?;
    Ok(ActivityRunRecord {
        persona: row.get(0)?,
        agent_type: row.get(1)?,
        created_at,
        started_at: created_at,
        source: ActivityActorRun {
            work_item_id: row.get(3)?,
            execution_id: row.get(4)?,
            run_id: row.get(5)?,
        },
    })
}

fn started_run_record(row: &Row<'_>) -> rusqlite::Result<ActivityRunRecord> {
    let mut run = run_record(row)?;
    run.started_at = row.get(6)?;
    Ok(run)
}

fn started_runs(conn: &Connection, work_item_ids: &str) -> Result<Vec<ActivityRunRecord>> {
    let reached_worker = run_reached_worker("r");
    let first_cancelled = run_cancelled_before_launch("first_attempt");
    let previous_reached_worker = run_reached_worker("previous");
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT r.persona, e.driver, CAST(r.created_at AS INTEGER), e.work_item_id, e.id, r.id,
                CAST(COALESCE(
                    (SELECT MIN(CAST(first_attempt.created_at AS INTEGER))
                     FROM work_runs first_attempt
                     WHERE first_attempt.execution_id = e.id
                       AND (CAST(first_attempt.created_at AS INTEGER), first_attempt.rowid)
                           < (CAST(r.created_at AS INTEGER), r.rowid)
                       AND {first_cancelled}
                       AND NOT EXISTS (
                           SELECT 1 FROM work_runs previous
                           WHERE previous.execution_id = e.id
                             AND (CAST(previous.created_at AS INTEGER), previous.rowid)
                                 < (CAST(r.created_at AS INTEGER), r.rowid)
                             AND {previous_reached_worker}
                       )),
                    CAST(r.created_at AS INTEGER)
                ) AS INTEGER)
         FROM work_executions e
         JOIN work_runs r ON r.execution_id = e.id
         WHERE e.work_item_id IN (SELECT value FROM json_each(?1))
           AND e.kind NOT IN ('pr_review', 'pr_review_guide', 'answer_agent')
           AND r.persona IS NOT NULL
           AND {reached_worker}"
    ))?;
    let runs = stmt
        .query_map(params![work_item_ids], started_run_record)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(runs)
}

fn coordinator_started(conn: &Connection, work_item_ids: &str) -> Result<Vec<ActivityCoordinatorStart>> {
    let background = StatusActor::BgCoordinator.as_str();
    let mut stmt = conn.prepare_cached(
        "SELECT r.id, r.start_requester
         FROM work_executions e
         JOIN work_runs r ON r.execution_id = e.id
         WHERE e.work_item_id IN (SELECT value FROM json_each(?1))
           AND r.start_requester IN (?2, ?3)",
    )?;
    let starts = stmt
        .query_map(
            params![work_item_ids, boss_protocol::LAST_STATUS_ACTOR_BOSS, background],
            |row| {
                Ok(ActivityCoordinatorStart {
                    run_id: row.get(0)?,
                    background: row.get::<_, String>(1)? == background,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(starts)
}

fn pr_runs(conn: &Connection, work_item_ids: &str, pr_urls: &str) -> Result<Vec<ActivityPrRun>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT r.persona, e.driver, CAST(r.created_at AS INTEGER), e.work_item_id, e.id, r.id, e.pr_url
         FROM work_executions e
         JOIN work_runs r ON r.execution_id = e.id
         WHERE e.work_item_id IN (SELECT value FROM json_each(?1))
           AND e.pr_url IN (SELECT value FROM json_each(?2))
           AND e.kind IN ({AUTHORING_KINDS})
           AND r.persona IS NOT NULL
           AND EXISTS (
               SELECT 1 FROM worker_launch_evidence le
               WHERE le.execution_id = e.id
                 AND (le.run_id = r.id OR le.run_id IS NULL)
           )
         ORDER BY CAST(r.created_at AS INTEGER), r.rowid"
    ))?;
    let runs = stmt
        .query_map(params![work_item_ids, pr_urls], |row| {
            Ok(ActivityPrRun {
                run: run_record(row)?,
                pr_url: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(runs)
}

/// Runs of every attempt, newest attempt first, so the feed can pick the one
/// that was running at the entry's time.
fn review_runs(conn: &Connection, batch_ids: &str) -> Result<Vec<ActivityReviewRun>> {
    let reached_worker = run_reached_worker("r");
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT r.persona, e.driver, CAST(r.created_at AS INTEGER), e.work_item_id, e.id, r.id,
                m.batch_id, m.role, m.status = 'reported'
         FROM pr_review_batch_members m
         JOIN work_executions e ON e.id = m.execution_id
         JOIN work_runs r ON r.execution_id = e.id
         WHERE m.batch_id IN (SELECT value FROM json_each(?1))
           AND r.persona IS NOT NULL
           AND {reached_worker}
         ORDER BY m.batch_id, m.role, m.attempt DESC, CAST(r.created_at AS INTEGER) DESC, r.rowid DESC"
    ))?;
    let runs = stmt
        .query_map(params![batch_ids], |row| {
            Ok(ActivityReviewRun {
                run: run_record(row)?,
                batch_id: row.get(6)?,
                role: row.get(7)?,
                reported: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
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
    use boss_engine_storage_values::work_item_history::{
        ActivityActorFacts, ActivityFeedSnapshot, START_EXECUTION_RUN_BASIS,
    };
    use rusqlite::params;

    use super::WorkDb;
    use crate::launch_evidence::{LaunchEvidenceInput, TreatmentApplications};
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};
    use crate::{CreateExecutionInput, DriverAllocationWait, ExecutionKind, ExecutionStatus};

    const PR: &str = "https://github.com/example/repo/pull/7";

    fn snapshot_ids(snapshot: &ActivityFeedSnapshot) -> Vec<i64> {
        snapshot
            .rows
            .iter()
            .chain(&snapshot.context_rows)
            .map(|row| row.id)
            .collect()
    }

    fn facts_for(db: &WorkDb, snapshot: &ActivityFeedSnapshot) -> ActivityActorFacts {
        db.activity_actor_facts(snapshot, &snapshot_ids(snapshot)).unwrap()
    }

    fn record_launch(db: &WorkDb, execution_id: &str) {
        db.record_launch_evidence(
            &LaunchEvidenceInput::builder()
                .execution_id(execution_id)
                .driver("claude")
                .model("test-model")
                .prompt("prompt")
                .applications(&TreatmentApplications::new())
                .transport("local")
                .build(),
        )
        .unwrap();
    }

    fn start_run(db: &WorkDb, execution_id: &str) -> String {
        db.start_execution_run(execution_id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap()
            .1
            .id
    }

    fn bind_pr(db: &WorkDb, execution_id: &str, work_item_id: &str) {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET pr_url = ?2 WHERE id = ?1",
            params![execution_id, PR],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
             VALUES (?1, 'pr_url', ?2, 'engine', '2000000000', 'test')",
            params![work_item_id, PR],
        )
        .unwrap();
    }

    #[test]
    fn facts_come_from_the_recorded_runs_and_creator() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Activity");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        start_run(&db, &execution.id);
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
        let facts = facts_for(&db, &snapshot);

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
        let facts = facts_for(&db, &snapshot);
        assert!(matches!(facts.coordinator_created.as_slice(), [created] if created.background));
    }

    #[test]
    fn actor_lookups_use_only_the_named_ledger_rows() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let first = create_test_chore(&db, &product.id, "First");
        let second = create_test_chore(&db, &product.id, "Second");
        start_run(&db, &create_ready_chore_execution(&db, first.id.clone()).id);
        start_run(&db, &create_ready_chore_execution(&db, second.id.clone()).id);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let first_ids: Vec<i64> = snapshot
            .context_rows
            .iter()
            .chain(&snapshot.rows)
            .filter(|row| row.work_item_id == first.id && row.basis == START_EXECUTION_RUN_BASIS)
            .map(|row| row.id)
            .collect();
        assert!(!first_ids.is_empty());
        let facts = db.activity_actor_facts(&snapshot, &first_ids).unwrap();
        assert_eq!(facts.started_runs.len(), 1);
        assert_eq!(facts.started_runs[0].source.work_item_id, first.id);
    }

    #[test]
    fn pr_runs_omit_review_executions_sharing_the_url() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "PR work");
        let authoring = create_ready_chore_execution(&db, chore.id.clone());
        let authoring_run = start_run(&db, &authoring.id);
        record_launch(&db, &authoring.id);
        bind_pr(&db, &authoring.id, &chore.id);
        let review = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        start_run(&db, &review.id);
        record_launch(&db, &review.id);
        bind_pr(&db, &review.id, &chore.id);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let [run] = facts.pr_runs.as_slice() else {
            panic!("one authoring PR run, got {:?}", facts.pr_runs);
        };
        assert_eq!(run.run.source.run_id, authoring_run);
        assert_eq!(run.pr_url, PR);
    }

    #[test]
    fn pr_contributors_skip_a_cancelled_pre_launch_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Deferred launch");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let cancelled = start_run(&db, &execution.id);
        let wait = DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        db.defer_provider_launch(&execution.id, &wait).unwrap();
        let launched = start_run(&db, &execution.id);
        record_launch(&db, &execution.id);
        bind_pr(&db, &execution.id, &chore.id);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let [run] = facts.pr_runs.as_slice() else {
            panic!("the launched run, got {:?}", facts.pr_runs);
        };
        let persona: String = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT persona FROM work_runs WHERE id = ?1",
                params![launched],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run.run.source.run_id, launched);
        assert_eq!(run.run.persona, persona);
        assert_ne!(run.run.source.run_id, cancelled);
    }

    #[test]
    fn started_runs_skip_a_cancelled_pre_launch_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Deferred start");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let cancelled = start_run(&db, &execution.id);
        let first_created_at: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT CAST(created_at AS INTEGER) FROM work_runs WHERE id = ?1",
                params![cancelled],
                |row| row.get(0),
            )
            .unwrap();
        let original_start = first_created_at - 60;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs SET created_at = ?2 WHERE id = ?1",
                params![cancelled, original_start.to_string()],
            )
            .unwrap();
        let wait = DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        db.defer_provider_launch(&execution.id, &wait).unwrap();
        // No launch evidence yet: the live run must still be attributable.
        let launched = start_run(&db, &execution.id);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let [run] = facts.started_runs.as_slice() else {
            panic!("only the launched run, got {:?}", facts.started_runs);
        };
        assert_eq!(run.source.run_id, launched);
        assert_ne!(run.source.run_id, cancelled);
        // The replacement is matched to the Started row written for the
        // cancelled attempt, even though it was created a minute later.
        assert_eq!(run.started_at, original_start);
        assert!(run.created_at > run.started_at);
    }

    #[test]
    fn a_later_automatic_run_does_not_inherit_the_deferred_start_time() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Deferred then automatic");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let cancelled = start_run(&db, &execution.id);
        let original_start: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT CAST(created_at AS INTEGER) FROM work_runs WHERE id = ?1",
                params![cancelled],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            - 120;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_runs SET created_at = ?2 WHERE id = ?1",
                params![cancelled, original_start.to_string()],
            )
            .unwrap();
        let wait = DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        db.defer_provider_launch(&execution.id, &wait).unwrap();
        let replacement = start_run(&db, &execution.id);
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_runs SET status = 'completed', finished_at = '1' WHERE id = ?1",
                params![replacement],
            )
            .unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'ready' WHERE id = ?1",
                params![execution.id],
            )
            .unwrap();
        }
        let automatic = start_run(&db, &execution.id);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let replacement = facts
            .started_runs
            .iter()
            .find(|run| run.source.run_id == replacement)
            .expect("replacement run");
        let automatic = facts
            .started_runs
            .iter()
            .find(|run| run.source.run_id == automatic)
            .expect("later automatic run");
        assert_eq!(replacement.started_at, original_start);
        assert_eq!(automatic.started_at, automatic.created_at);
        assert_ne!(automatic.started_at, original_start);
    }

    #[test]
    fn a_cancelled_run_with_launch_evidence_stays_attributable() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Launched then cancelled");
        let execution = create_ready_chore_execution(&db, chore.id.clone());
        let launched = start_run(&db, &execution.id);
        record_launch(&db, &execution.id);
        let wait = DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        db.defer_provider_launch(&execution.id, &wait).unwrap();
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let [run] = facts.started_runs.as_slice() else {
            panic!("the launched cancelled run, got {:?}", facts.started_runs);
        };
        assert_eq!(run.source.run_id, launched);
    }

    #[test]
    fn review_runs_keep_each_attempt_and_reported_follows_member_status() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Review");
        let first = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let retry = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let supervisor = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let first_run = start_run(&db, &first.id);
        let retry_run = start_run(&db, &retry.id);
        start_run(&db, &supervisor.id);
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_batches
             (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('batch-actors', ?1, 'base', '{}', '1', 'pre_merge', 7, ?2, 'collecting', 'head', '1')",
            params![chore.id, PR],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members
             (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, status, updated_at, execution_id)
             VALUES
             ('m-first', 'batch-actors', 1, '1', 'medium', 'claude', 'test', 'claude_reviewer', 'reported', '1', ?1),
             ('m-retry', 'batch-actors', 2, '2', 'medium', 'claude', 'test', 'claude_reviewer', 'running', '2', ?2),
             ('m-sup', 'batch-actors', 1, '1', 'medium', 'claude', 'test', 'supervisor', 'reported', '1', ?3)",
            params![first.id, retry.id, supervisor.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis, detail)
             VALUES (?1, 'review_batch', 'started', 'engine', '2000000000', 'test', ?2)",
            params![chore.id, serde_json::json!({"batch_id": "batch-actors"}).to_string()],
        )
        .unwrap();
        drop(conn);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let reviewers: Vec<_> = facts
            .review_runs
            .iter()
            .filter(|member| member.role == "claude_reviewer")
            .collect();
        assert_eq!(reviewers.len(), 2);
        assert_eq!(reviewers[0].run.source.run_id, retry_run);
        assert!(!reviewers[0].reported);
        assert_eq!(reviewers[1].run.source.run_id, first_run);
        assert!(reviewers[1].reported);
        let supervisor_runs: Vec<_> = facts
            .review_runs
            .iter()
            .filter(|member| member.role == "supervisor")
            .collect();
        assert_eq!(supervisor_runs.len(), 1);
        assert!(supervisor_runs[0].reported);
    }

    #[test]
    fn review_runs_skip_a_cancelled_pre_launch_run() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "Deferred review");
        let execution = |kind| {
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&chore.id)
                    .kind(kind)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap()
        };
        let cancelled_execution = execution(ExecutionKind::PrReview);
        let live_execution = execution(ExecutionKind::PrReview);
        let cancelled = start_run(&db, &cancelled_execution.id);
        let wait = DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        db.defer_provider_launch(&cancelled_execution.id, &wait).unwrap();
        let live = start_run(&db, &live_execution.id);
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_batches
             (id, cycle_root_id, base_sha, classification_json, created_at, phase, pr_number, pr_url, status, target_sha, updated_at)
             VALUES ('batch-deferred', ?1, 'base', '{}', '1', 'pre_merge', 7, ?2, 'collecting', 'head', '1')",
            params![chore.id, PR],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batch_members
             (id, batch_id, attempt, created_at, provider_effort, requested_driver, resolved_model, role, status, updated_at, execution_id)
             VALUES
             ('m-cancelled', 'batch-deferred', 1, '1', 'medium', 'claude', 'test', 'claude_reviewer', 'failed', '1', ?1),
             ('m-live', 'batch-deferred', 2, '2', 'medium', 'claude', 'test', 'claude_reviewer', 'running', '2', ?2)",
            params![cancelled_execution.id, live_execution.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis, detail)
             VALUES (?1, 'review_batch', 'started', 'engine', '2000000000', 'test', ?2)",
            params![chore.id, serde_json::json!({"batch_id": "batch-deferred"}).to_string()],
        )
        .unwrap();
        drop(conn);
        let snapshot = db.activity_feed_snapshot(None, 100, 1000).unwrap();
        let facts = facts_for(&db, &snapshot);
        let reviewers: Vec<_> = facts
            .review_runs
            .iter()
            .filter(|member| member.role == "claude_reviewer")
            .collect();
        let [reviewer] = reviewers.as_slice() else {
            panic!("only the launched reviewer, got {:?}", facts.review_runs);
        };
        assert_eq!(reviewer.run.source.run_id, live);
        assert_ne!(reviewer.run.source.run_id, cancelled);
    }
}
