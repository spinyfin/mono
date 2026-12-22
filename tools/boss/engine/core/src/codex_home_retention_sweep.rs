//! Periodic reclaim of Boss-owned Codex and Claude input homes past retention policy.
//!
//! Loads recorded roots exclusively from
//! `work_executions.driver_runtime_state` (see
//! [`boss_engine_driver::codex::CodexRuntimeState`]), classifies live vs
//! terminal from **execution status**, and hands the candidate list to
//! [`boss_engine_codex_rollout_retention`]. Never:
//!
//! - infers a home from the engine environment / `$CODEX_HOME` / `~/.codex`
//! - deletes a path that is not recorded on an execution row
//! - judges liveness from file mtime
//!
//! Cleanup is best-effort and non-fatal: a reclaim error is logged and the
//! next pass retries. Idempotent when a home is already gone.

use std::sync::Arc;
use std::time::Duration;

use boss_engine_codex_rollout_retention as retention;
use boss_engine_driver::codex::assert_codex_home_safe_to_delete;

use crate::work::WorkDb;

/// How often the retention pass runs. Same order of magnitude as the
/// terminal-execution row prune: reclaim is not time-critical once the
/// policy window has elapsed.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Counts from one pass; logged when anything was reclaimed or errored.
#[derive(Debug, Default, PartialEq, Eq, bon::Builder)]
pub struct CodexHomeRetentionSweepOutcome {
    #[builder(default)]
    pub scanned: u64,
    #[builder(default)]
    pub deleted: u64,
    #[builder(default)]
    pub already_absent: u64,
    #[builder(default)]
    pub deleted_bytes: u64,
    #[builder(default)]
    pub skipped_live: u64,
    #[builder(default)]
    pub kept_in_policy: u64,
    #[builder(default)]
    pub errors: u64,
}

impl crate::sweep_loop::SweepOutcome for CodexHomeRetentionSweepOutcome {
    fn has_activity(&self) -> bool {
        self.deleted > 0 || self.errors > 0
    }

    fn log(&self) {
        tracing::info!(
            scanned = self.scanned,
            deleted = self.deleted,
            already_absent = self.already_absent,
            deleted_bytes = self.deleted_bytes,
            skipped_live = self.skipped_live,
            kept_in_policy = self.kept_in_policy,
            errors = self.errors,
            "codex-home retention sweep: reclaimed Boss-owned CODEX_HOME trees past policy",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
pub fn spawn_loop(work_db: Arc<WorkDb>, interval: Duration) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        async move { run_one_pass(work_db.as_ref(), false).await }
    })
}

/// Run a single reclaim pass with the default policy.
pub async fn run_one_pass(work_db: &WorkDb, dry_run: bool) -> CodexHomeRetentionSweepOutcome {
    run_one_pass_with_policy(work_db, &retention::CodexHomeRetentionPolicy::default(), dry_run).await
}

/// Run a single reclaim pass with an explicit policy (bossctl / tests).
pub async fn run_one_pass_with_policy(
    work_db: &WorkDb,
    policy: &retention::CodexHomeRetentionPolicy,
    dry_run: bool,
) -> CodexHomeRetentionSweepOutcome {
    // Same rewrite as the Grok-home sweep: Codex live recording already
    // watches the durable store, but historical rows can still point at a
    // reclaimed `$TMPDIR/boss-codex-homes/...` path. `bossctl codex-homes`
    // must not delete those homes while the DB still names them.
    work_db.apply_durable_transcript_path_backfill();

    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();

    let executions = match work_db.list_executions_with_driver_runtime_state() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "codex-home retention sweep: failed to list executions with runtime state; skipping"
            );
            return CodexHomeRetentionSweepOutcome::default();
        }
    };

    let mut homes = Vec::new();
    for execution in &executions {
        let Some(state) = execution.driver_runtime_state.as_ref() else {
            continue;
        };
        let Some(home) = boss_engine_driver::initial_prompt::owned_home_from_runtime_state(state) else {
            continue;
        };
        let age_anchor_epoch = execution
            .finished_epoch()
            .or_else(|| execution.created_epoch())
            .unwrap_or(now_epoch);
        // Live = non-terminal. Ready/queued rows that somehow hold a
        // recorded home (e.g. re-dispatch after partial provision) stay
        // protected until they finish.
        let is_live = !execution.status.is_terminal();
        let size_bytes = retention::directory_size_bytes(&home);
        homes.push(retention::OwnedCodexHome {
            path: home,
            execution_id: execution.id.clone(),
            is_live,
            age_anchor_epoch,
            size_bytes,
        });
    }

    if homes.is_empty() {
        return CodexHomeRetentionSweepOutcome::default();
    }

    match retention::execute_reclaim(&homes, now_epoch, policy, dry_run, &assert_codex_home_safe_to_delete) {
        Ok(report) => {
            for error in &report.errors {
                tracing::warn!(%error, "codex-home retention sweep: failed to reclaim a recorded root");
            }
            CodexHomeRetentionSweepOutcome {
                scanned: report.scanned as u64,
                deleted: report.deleted.len() as u64,
                already_absent: report.already_absent.len() as u64,
                deleted_bytes: report.deleted_bytes,
                skipped_live: report.skipped_live as u64,
                kept_in_policy: report.kept_in_policy as u64,
                errors: report.errors.len() as u64,
            }
        }
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "codex-home retention sweep: execute_reclaim failed; skipping this pass"
            );
            CodexHomeRetentionSweepOutcome::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use crate::work::CreateChoreInput;
    use boss_engine_driver::codex::CodexRuntimeState;
    use boss_protocol::DriverRuntimeState;
    use boss_work_db::WorkDbTestCreators;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now_epoch() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn seed_execution_with_home(
        db: &WorkDb,
        work_item_id: &str,
        status: &str,
        finished_at: i64,
        codex_home: &std::path::Path,
    ) -> String {
        let execution = db
            .request_execution(
                boss_protocol::RequestExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = ?2, finished_at = ?3, created_at = ?3 WHERE id = ?1",
                rusqlite::params![execution.id, status, finished_at.to_string()],
            )
            .unwrap();
        }
        let state = CodexRuntimeState {
            codex_home: codex_home.to_path_buf(),
            auth_source_path: PathBuf::from("/tmp/source-auth.json"),
            auth_fingerprint: "fp".into(),
            auth_policy: "SnapshotWithRefreshAdoption".into(),
        }
        .to_driver_runtime_state();
        db.set_driver_runtime_state(&execution.id, Some(&state)).unwrap();
        execution.id
    }

    /// Driven by a test-owned current-thread runtime rather than
    /// `#[tokio::test]` so the homes-root override can be held for the
    /// whole sweep instead of only around the `set_var`. Releasing it early
    /// left the rest of this test running against a root any parallel test
    /// in this binary could move out from under it; `block_on` keeps the
    /// guard out of every `.await` (`clippy::await_holding_lock`) without
    /// giving up that coverage.
    #[test]
    fn sweep_reclaims_only_recorded_terminal_roots_past_age() {
        let tmp = tempfile::tempdir().unwrap();
        let homes_root = tmp.path().join("boss-codex-homes");
        std::fs::create_dir_all(&homes_root).unwrap();

        // Point the safety check at our temp homes root for the duration.
        let _env_guard = boss_engine_driver::test_support::codex_homes_override(&homes_root);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(sweep_reclaims_only_recorded_terminal_roots_past_age_body(&homes_root));
    }

    async fn sweep_reclaims_only_recorded_terminal_roots_past_age_body(homes_root: &std::path::Path) {
        let (_dir, db) = open_db();
        let product_id = create_test_product_with_repo(&db, "p", Some("https://github.com/test/repo")).id;
        // Separate work items so a live execution is not superseded by a
        // later request_execution on the same item.
        let chore = |name: &str| {
            db.create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name(name.to_owned())
                    .build(),
            )
            .unwrap()
            .id
        };
        let old_item = chore("codex-retention-old");
        let live_item = chore("codex-retention-live");
        let recent_item = chore("codex-retention-recent");

        let now = now_epoch();
        let old_home = homes_root.join("old-run");
        let live_home = homes_root.join("live-run");
        let recent_home = homes_root.join("recent-run");
        for p in [&old_home, &live_home, &recent_home] {
            std::fs::create_dir_all(p.join("sessions")).unwrap();
            std::fs::write(p.join("marker"), "x").unwrap();
        }

        seed_execution_with_home(&db, &old_item, "completed", now - 40 * 24 * 60 * 60, &old_home);
        seed_execution_with_home(&db, &live_item, "running", now - 40 * 24 * 60 * 60, &live_home);
        seed_execution_with_home(&db, &recent_item, "completed", now - 60, &recent_home);

        let mut claude_homes = Vec::new();
        for (name, status) in [("claude-old", "completed"), ("claude-live", "running")] {
            let workspace = tempfile::tempdir().unwrap();
            let runtime = crate::driver::AgentDriver::provision_workspace(
                &crate::driver::ClaudeDriver,
                workspace.path(),
                "private retained brief",
                name,
            )
            .await
            .unwrap()
            .unwrap();
            let home = PathBuf::from(runtime.as_value()["initial_prompt_home"].as_str().unwrap());
            let id = seed_execution_with_home(&db, &chore(name), status, now - 40 * 24 * 60 * 60, &home);
            db.set_driver_runtime_state(&id, Some(&runtime)).unwrap();
            claude_homes.push(home);
        }

        // An unrecorded home under the root must never be touched.
        let orphan = homes_root.join("orphan-unrecorded");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("marker"), "y").unwrap();

        // Sanity: safety accepts the old terminal home under the env root.
        assert_codex_home_safe_to_delete(&old_home)
            .unwrap_or_else(|e| panic!("old_home must be safe to delete under homes root: {e:#}"));

        let listed = db.list_executions_with_driver_runtime_state().unwrap();
        assert_eq!(
            listed.len(),
            5,
            "five executions should carry recorded runtime state; got {listed:?}"
        );

        let policy = retention::CodexHomeRetentionPolicy::new(Duration::from_secs(14 * 24 * 60 * 60), u64::MAX);
        let outcome = run_one_pass_with_policy(&db, &policy, false).await;
        assert_eq!(outcome.errors, 0, "reclaim errors should be empty: {outcome:?}");
        assert_eq!(
            outcome.deleted, 2,
            "only the old terminal homes are reclaimed: {outcome:?}"
        );
        assert_eq!(outcome.skipped_live, 2, "{outcome:?}");
        assert!(!old_home.exists(), "old terminal home must be gone");
        assert!(live_home.join("marker").is_file(), "live home must survive");
        assert!(recent_home.join("marker").is_file(), "recent terminal home kept");
        assert!(orphan.join("marker").is_file(), "unrecorded root must never be deleted");

        assert!(!claude_homes[0].exists(), "old Claude input must be reclaimed");
        assert_eq!(
            std::fs::read_to_string(claude_homes[1].join("initial-prompt.txt")).unwrap(),
            "private retained brief"
        );

        // Idempotent second pass.
        let outcome2 = run_one_pass_with_policy(&db, &policy, false).await;
        assert_eq!(outcome2.errors, 0, "{outcome2:?}");
        assert_eq!(
            outcome2.already_absent, 2,
            "the missing homes are reported separately: {outcome2:?}"
        );
        assert!(!crate::sweep_loop::SweepOutcome::has_activity(&outcome2));
        assert_eq!(
            outcome2.deleted, 0,
            "already-gone paths are not fresh reclaim: {outcome2:?}"
        );
    }

    /// Mirrors
    /// `grok_home_retention_sweep::backfill_rewrites_a_dead_grok_pointer_before_reclaim`:
    /// drives the backfill through a real codex home + durable sessions dir
    /// and a real sweep reclaim, so a layout drift in
    /// [`boss_engine_driver::codex::codex_homes_root_and_home_for_run`] (the
    /// `boss-codex-homes/<run>/sessions/...` shape, with no intermediate
    /// home leaf unlike grok's `grok-home/sessions`) would fail this test
    /// instead of only the path-helper unit test.
    #[test]
    fn backfill_rewrites_a_dead_codex_pointer_before_reclaim() {
        let tmp = tempfile::tempdir().unwrap();
        let homes_root = tmp.path().join("boss-codex-homes");
        let transcripts = tmp.path().join("executions");
        std::fs::create_dir_all(&homes_root).unwrap();
        let _homes = boss_engine_driver::test_support::codex_homes_override(&homes_root);
        let _store = boss_engine_driver::test_support::transcript_store_override(&transcripts);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(backfill_rewrites_a_dead_codex_pointer_before_reclaim_body());
    }

    async fn backfill_rewrites_a_dead_codex_pointer_before_reclaim_body() {
        use boss_engine_driver::codex::codex_home_for_run;
        use boss_engine_driver::transcript_store::{durable_sessions_dir, provision_durable_sessions};

        let (_dir, db) = open_db();
        let product_id = create_test_product_with_repo(&db, "p", Some("https://github.com/test/repo")).id;
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("codex-transcript-backfill".to_owned())
                    .build(),
            )
            .unwrap()
            .id;
        let execution = db
            .request_execution(
                boss_protocol::RequestExecutionInput::builder()
                    .work_item_id(chore)
                    .build(),
            )
            .unwrap();
        let (execution, _run) = db
            .start_execution_run(
                &execution.id,
                "worker-1",
                "mono",
                "lease-1",
                "mono-agent-001",
                "/tmp/mono-agent-001",
            )
            .unwrap();

        let codex_home = codex_home_for_run(&execution.id).unwrap();
        std::fs::create_dir_all(&codex_home).unwrap();
        provision_durable_sessions(&codex_home, "codex", &execution.id).unwrap();

        let stamped = codex_home
            .join("sessions")
            .join("2026")
            .join("09")
            .join("04")
            .join("rollout.jsonl");
        std::fs::create_dir_all(stamped.parent().unwrap()).unwrap();
        std::fs::write(&stamped, "{\"session\":\"legacy\"}\n").unwrap();

        // Simulate the pre-fix writer: persist the ephemeral stamp.
        db.set_run_transcript_path_if_unset(&execution.id, stamped.to_str().unwrap())
            .unwrap();

        let now = now_epoch();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = ?2, finished_at = ?3, created_at = ?3 WHERE id = ?1",
                rusqlite::params![execution.id, "completed", (now - 40 * 24 * 60 * 60).to_string()],
            )
            .unwrap();
        }
        let state = CodexRuntimeState {
            codex_home: codex_home.clone(),
            auth_source_path: PathBuf::from("/tmp/source-auth.json"),
            auth_fingerprint: "fp".into(),
            auth_policy: "SnapshotWithRefreshAdoption".into(),
        }
        .to_driver_runtime_state();
        db.set_driver_runtime_state(&execution.id, Some(&state)).unwrap();

        let policy = retention::CodexHomeRetentionPolicy::new(Duration::from_secs(14 * 24 * 60 * 60), u64::MAX);
        let outcome = run_one_pass_with_policy(&db, &policy, false).await;
        assert_eq!(outcome.errors, 0, "{outcome:?}");
        assert_eq!(outcome.deleted, 1, "{outcome:?}");
        assert!(!stamped.exists(), "ephemeral stamp must be gone after reclaim");

        let stored = db
            .transcript_path_for_execution(&execution.id)
            .unwrap()
            .expect("backfill must have rewritten the ephemeral pointer");
        assert_ne!(stored, stamped.to_string_lossy());
        let expected = durable_sessions_dir(
            &boss_engine_driver::transcript_store::transcript_store_root().unwrap(),
            "codex",
            &execution.id,
        )
        .unwrap()
        .join("2026")
        .join("09")
        .join("04")
        .join("rollout.jsonl");
        assert_eq!(
            std::fs::canonicalize(&stored).unwrap(),
            std::fs::canonicalize(&expected).unwrap(),
            "backfill must land on the durable sessions file (modulo macOS /tmp vs /private/tmp)"
        );
        assert!(
            std::path::Path::new(&stored).is_file(),
            "backfilled transcript_path must resolve after reclaim: {stored}"
        );
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), "{\"session\":\"legacy\"}\n");
    }

    #[tokio::test]
    async fn sweep_is_noop_without_runtime_state() {
        let (_dir, db) = open_db();
        let outcome = run_one_pass(&db, false).await;
        assert_eq!(outcome, CodexHomeRetentionSweepOutcome::default());
    }

    #[tokio::test]
    async fn sweep_skips_non_codex_runtime_payloads() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "c");
        let execution = create_ready_chore_execution(&db, &chore.id);
        db.set_driver_runtime_state(
            &execution.id,
            Some(&DriverRuntimeState::new(serde_json::json!({"other": true}))),
        )
        .unwrap();
        let outcome = run_one_pass(&db, false).await;
        assert_eq!(outcome.scanned, 0);
        assert_eq!(outcome.deleted, 0);
    }
}
