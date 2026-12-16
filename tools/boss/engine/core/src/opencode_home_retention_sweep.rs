//! Reclaim only recorded, terminal opencode homes using shared retention policy.

use std::{sync::Arc, time::Duration};

use boss_engine_driver::opencode::{OpencodeRuntimeState, home};
use boss_engine_driver_home_retention::{OwnedHome, RetentionPolicy, directory_size_bytes, plan_reclaim};

pub fn spawn_loop(db: Arc<crate::work::WorkDb>) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(Duration::from_secs(3600), move || {
        let db = db.clone();
        async move {
            // Reclaim regardless of the launch kill switch: when opencode is
            // disabled no new homes appear, but homes from earlier runs still
            // need to age out. The sweep only touches recorded, terminal,
            // Boss-owned homes.
            match run_one_pass(&db) {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(%error, "opencode retention failed");
                    Outcome {
                        errors: 1,
                        ..Default::default()
                    }
                }
            }
        }
    })
}

#[derive(Default)]
pub struct Outcome {
    deleted: usize,
    errors: usize,
}

impl crate::sweep_loop::SweepOutcome for Outcome {
    fn has_activity(&self) -> bool {
        self.deleted > 0 || self.errors > 0
    }
    fn log(&self) {
        tracing::info!(deleted = self.deleted, errors = self.errors, "opencode home retention");
    }
}

pub fn run_one_pass(db: &crate::work::WorkDb) -> anyhow::Result<Outcome> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let policy = RetentionPolicy::from_env(
        "BOSS_OPENCODE_HOME_RETENTION_DAYS",
        "BOSS_OPENCODE_HOME_MAX_BYTES",
        14,
        500 * 1024 * 1024,
    );
    let mut homes = Vec::new();
    let mut states = std::collections::HashMap::new();
    for execution in db.list_executions_with_driver_runtime_state()? {
        let Some(state) = execution
            .driver_runtime_state
            .as_ref()
            .and_then(|s| OpencodeRuntimeState::from_driver_runtime_state(s).ok())
        else {
            continue;
        };
        let path = state.opencode_home.clone();
        if let Err(error) = home::assert_safe_to_delete(&path) {
            tracing::warn!(
                %error,
                execution_id = %execution.id,
                path = %path.display(),
                "opencode retention skipped an unsafe recorded home"
            );
            continue;
        }
        homes.push(OwnedHome {
            size_bytes: directory_size_bytes(&path),
            path: path.clone(),
            execution_id: execution.id.clone(),
            is_live: !execution.status.is_terminal(),
            age_anchor_epoch: execution
                .finished_epoch()
                .or_else(|| execution.created_epoch())
                .unwrap_or(now),
        });
        states.insert(path, state);
    }
    let mut outcome = Outcome::default();
    for path in plan_reclaim(&homes, now, &policy).to_delete {
        // Teardown also removes credentials left by a crashed engine. Durable
        // session journals are symlink targets and survive removing this home.
        match home::teardown(&states[&path]).and_then(|()| home::reclaim(&path)) {
            Ok(()) => outcome.deleted += 1,
            Err(error) => {
                outcome.errors += 1;
                tracing::warn!(%error, "opencode home reclaim failed");
            }
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    #[test]
    fn retention_skips_unsafe_recorded_paths_without_aborting_the_pass() {
        let (dir, db) = open_db();
        let _homes = boss_engine_driver::test_support::opencode_homes_override(&dir.path().join("homes"));
        let product = create_test_product(&db);
        for (name, path) in [
            ("finished", home::home_for_run("finished").unwrap()),
            ("escaped", dir.path().join("outside-home")),
        ] {
            let chore = create_test_chore(&db, &product.id, name);
            let execution = create_ready_chore_execution(&db, &chore.id);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("bedrock-token"), "FAKE_TEST_TOKEN").unwrap();
            let state = OpencodeRuntimeState::builder()
                .harness(boss_engine_driver::HARNESS_OPENCODE)
                .opencode_home(path.clone())
                .workspace_path(dir.path().join("workspace"))
                .socket_path(home::socket_path(&path))
                .journal_path(dir.path().join("durable.jsonl"))
                .build();
            db.set_driver_runtime_state(&execution.id, Some(&state.to_driver_runtime_state()))
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status='completed', finished_at='1', created_at='1' WHERE id=?1",
                    rusqlite::params![execution.id],
                )
                .unwrap();
        }
        let outcome = run_one_pass(&db).unwrap();
        assert_eq!(outcome.errors, 0);
        assert!(!home::home_for_run("finished").unwrap().exists());
        assert!(dir.path().join("outside-home").exists());
    }
}
