//! The arm each PR family was first assigned in each experiment.
//!
//! One row per family and experiment, written once and never updated. A launch
//! settles its family's arms here before it composes a prompt, so two first
//! launches that race agree on one arm even when the split flag moves between
//! them: the insert that commits first decides, and the other launch reads it
//! back.
//!
//! `stopped` is never stored. It records that an experiment was withdrawn from
//! one execution, which `work_executions.experiment_arms` holds, and withdrawing
//! an experiment does not change the arm a family was assigned. When the
//! experiment runs again, the family is still in that arm.
//!
//! Families that launched before the table existed are seeded from what their
//! launches recorded, the first time anything assigns them or records a launch
//! for them, and always before a new arm is inserted. Their arms are carried
//! over, never drawn again.

use std::collections::BTreeMap;

use super::execution_launch_config::{ARM_STOPPED, ARM_VALUES, parse_arm_set};
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261223_1900_experiment_family_assignments";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS experiment_family_assignments (
            family_root TEXT NOT NULL,
            experiment_key TEXT NOT NULL,
            arm TEXT NOT NULL CHECK (arm != 'stopped'),
            assigned_at TEXT NOT NULL,
            PRIMARY KEY (family_root, experiment_key)
        ) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn assigned(conn: &Connection, family_root: &str) -> Result<BTreeMap<String, String>> {
    let mut statement =
        conn.prepare("SELECT experiment_key, arm FROM experiment_family_assignments WHERE family_root = ?1")?;
    let rows = statement.query_map([family_root], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The arm of the earliest launch in the family that recorded each key.
///
/// A launch whose record was later rewritten to `stopped` still counts with the
/// arm it launched under, read from its launch evidence. Without evidence that
/// arm is unknown, and the family's next launch that kept one decides. An
/// unreadable stored set is skipped: it cannot say what the family holds.
fn recorded_by_launches(conn: &Connection, family_root: &str) -> Result<BTreeMap<String, String>> {
    let sql = format!(
        "{} SELECT e.id, e.experiment_arms
         FROM work_executions e
         WHERE e.experiment_arms IS NOT NULL
           AND e.model IS NOT NULL AND e.model != ''
           AND (
               e.work_item_id IN (SELECT task_id FROM roots)
               OR (e.kind = 'pr_review_guide' AND e.owner_task_id IN (SELECT task_id FROM roots))
           )
         ORDER BY CAST(COALESCE(e.started_at, e.created_at) AS INTEGER), e.id",
        family_outcomes::family_cte("?1")
    );
    let mut launches = conn.prepare(&sql)?;
    let mut evidence = conn
        .prepare("SELECT arms FROM worker_launch_evidence WHERE execution_id = ?1 AND arms IS NOT NULL ORDER BY id")?;
    let launches = launches
        .query_map([family_root], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut held = BTreeMap::new();
    for (execution_id, text) in launches {
        let Some(mut arms) = parse_arm_set(&text) else {
            continue;
        };
        if arms.values().any(|arm| arm == ARM_STOPPED) {
            for launched_with in evidence.query_map([&execution_id], |row| row.get::<_, String>(0))? {
                for (key, arm) in parse_arm_set(&launched_with?).unwrap_or_default() {
                    // Only the first evidence that names an arm fills the key in.
                    if arm != ARM_STOPPED
                        && let Some(stored) = arms.get_mut(&key)
                        && stored == ARM_STOPPED
                    {
                        *stored = arm;
                    }
                }
            }
        }
        for (key, arm) in arms {
            if arm != ARM_STOPPED {
                held.entry(key).or_insert(arm);
            }
        }
    }
    Ok(held)
}

fn insert_missing(conn: &Connection, family_root: &str, arms: &BTreeMap<String, String>) -> Result<()> {
    let now = now_string();
    for (key, arm) in arms {
        if arm == ARM_STOPPED {
            continue;
        }
        anyhow::ensure!(
            ARM_VALUES.contains(&arm.as_str()),
            "{arm:?} is not an experiment arm (experiment {key})"
        );
        conn.execute(
            "INSERT OR IGNORE INTO experiment_family_assignments (family_root, experiment_key, arm, assigned_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![family_root, key, arm, now],
        )?;
    }
    Ok(())
}

/// Make what the family's launches recorded durable, in the caller's
/// transaction. Called when a launch is recorded, and before a stop rewrites an
/// arm in place.
pub(crate) fn seed_from_launches(conn: &Connection, family_root: &str) -> Result<()> {
    insert_missing(conn, family_root, &recorded_by_launches(conn, family_root)?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The arm `family_root_id` holds in each experiment it has been assigned
    /// in. Never contains `stopped`.
    pub fn experiment_family_arms(&self, family_root_id: &str) -> Result<BTreeMap<String, String>> {
        let conn = self.connect()?;
        let mut held = assigned(&conn, family_root_id)?;
        for (key, arm) in recorded_by_launches(&conn, family_root_id)? {
            held.entry(key).or_insert(arm);
        }
        Ok(held)
    }

    /// Assign `family_root_id` the `proposed` arm in every experiment it holds
    /// none in, and return the arms it holds afterwards.
    ///
    /// The read and the insert are one write transaction, so of two callers
    /// proposing different arms at the same time exactly one is kept and both
    /// get it back. The caller must use the returned arms, not its proposal.
    pub fn assign_experiment_family(
        &self,
        family_root_id: &str,
        proposed: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        seed_from_launches(&tx, family_root_id)?;
        insert_missing(&tx, family_root_id, proposed)?;
        let held = assigned(&tx, family_root_id)?;
        tx.commit()?;
        Ok(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};

    const KEY: &str = "alpha";

    fn arms(arm: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(KEY.to_owned(), arm.to_owned())])
    }

    fn execution(db: &WorkDb) -> WorkExecution {
        let product = create_test_product(db);
        let task = create_test_chore(db, &product.id, "family");
        create_ready_chore_execution(db, &task.id)
    }

    fn launch(db: &WorkDb, execution: &WorkExecution, arm: &str) {
        let encoded = serde_json::to_string(&arms(arm)).unwrap();
        db.record_execution_launch(
            &ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver("claude")
                .model("opus")
                .experiment_arms(&encoded)
                .build(),
        )
        .unwrap();
    }

    /// Put the database back to before the table held anything, as it is for a
    /// family that launched under an older engine.
    fn forget(db: &WorkDb) {
        db.connect()
            .unwrap()
            .execute("DELETE FROM experiment_family_assignments", [])
            .unwrap();
    }

    #[test]
    fn the_first_assignment_wins_and_every_caller_gets_it_back() {
        let (_dir, db) = open_db();
        let root = execution(&db).work_item_id;
        assert!(db.experiment_family_arms(&root).unwrap().is_empty());
        assert_eq!(
            db.assign_experiment_family(&root, &arms("control")).unwrap(),
            arms("control")
        );
        assert_eq!(
            db.assign_experiment_family(&root, &arms("unsplit")).unwrap(),
            arms("control")
        );
        assert_eq!(db.experiment_family_arms(&root).unwrap(), arms("control"));
    }

    #[test]
    fn simultaneous_assignments_agree_on_one_arm() {
        let (_dir, db) = open_db();
        for _ in 0..10 {
            let root = execution(&db).work_item_id;
            let barrier = std::sync::Barrier::new(4);
            let results: Vec<_> = std::thread::scope(|scope| {
                let handles: Vec<_> = ["control", "unsplit", "treatment", "not_eligible"]
                    .into_iter()
                    .map(|arm| {
                        let (db, root, barrier) = (&db, &root, &barrier);
                        scope.spawn(move || {
                            barrier.wait();
                            db.assign_experiment_family(root, &arms(arm)).unwrap()
                        })
                    })
                    .collect();
                handles.into_iter().map(|handle| handle.join().unwrap()).collect()
            });
            let kept = db.experiment_family_arms(&root).unwrap();
            assert_eq!(kept.len(), 1);
            assert!(results.iter().all(|held| *held == kept), "{results:?} against {kept:?}");
        }
    }

    #[test]
    fn a_stopped_proposal_is_never_stored_and_an_unknown_arm_is_refused() {
        let (_dir, db) = open_db();
        let root = execution(&db).work_item_id;
        assert!(db.assign_experiment_family(&root, &arms("stopped")).unwrap().is_empty());
        assert!(db.assign_experiment_family(&root, &arms("purple")).is_err());
        assert!(db.experiment_family_arms(&root).unwrap().is_empty());
    }

    #[test]
    fn a_family_launched_before_the_table_existed_keeps_its_recorded_arm() {
        let (_dir, db) = open_db();
        let first = execution(&db);
        launch(&db, &first, "control");
        forget(&db);
        let root = &first.work_item_id;
        assert_eq!(db.experiment_family_arms(root).unwrap(), arms("control"));
        assert_eq!(
            db.assign_experiment_family(root, &arms("treatment")).unwrap(),
            arms("control")
        );
    }

    /// The only launch of a family is retried while the experiment is off. Its
    /// record becomes `stopped`; the family's assignment does not move, also
    /// when the table was empty until that retry.
    #[test]
    fn a_stop_rewrites_the_launch_and_not_the_assignment() {
        let (_dir, db) = open_db();
        let only = execution(&db);
        launch(&db, &only, "control");
        forget(&db);
        launch(&db, &only, "stopped");
        assert_eq!(
            db.stored_experiment_arms(&only.id).unwrap(),
            StoredExperimentArms::Recorded(serde_json::to_string(&arms("stopped")).unwrap())
        );
        assert_eq!(
            db.assign_experiment_family(&only.work_item_id, &arms("treatment"))
                .unwrap(),
            arms("control")
        );
    }

    /// The stop was written by an engine without the table: only the evidence
    /// of the first launch still names the arm.
    #[test]
    fn an_already_stopped_launch_is_recovered_from_its_evidence() {
        let (_dir, db) = open_db();
        let only = execution(&db);
        launch(&db, &only, "control");
        let applications =
            TreatmentApplications::from([(KEY.to_owned(), TreatmentApplication::not_applied("control"))]);
        for arm in ["control", "stopped"] {
            let encoded = serde_json::to_string(&arms(arm)).unwrap();
            db.record_launch_evidence(
                &LaunchEvidenceInput::builder()
                    .execution_id(&only.id)
                    .driver("claude")
                    .model("opus")
                    .prompt("prompt")
                    .arms(&encoded)
                    .applications(&applications)
                    .transport("tmux")
                    .build(),
            )
            .unwrap();
        }
        launch(&db, &only, "stopped");
        forget(&db);
        assert_eq!(db.experiment_family_arms(&only.work_item_id).unwrap(), arms("control"));
    }

    #[test]
    fn an_existing_database_gains_the_table_and_keeps_its_families() {
        let (dir, db) = open_db();
        let first = execution(&db);
        launch(&db, &first, "treatment");
        let path = dir.path().join("reopened.db");
        let conn = db.connect().unwrap();
        conn.execute_batch("DROP TABLE experiment_family_assignments").unwrap();
        conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()]).unwrap();
        drop(conn);
        let db = crate::test_support::open_with_cached_schema(path).unwrap();
        let applied: i64 = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                [MIGRATION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(applied, 1);
        assert_eq!(
            db.assign_experiment_family(&first.work_item_id, &arms("control"))
                .unwrap(),
            arms("treatment")
        );
    }
}
