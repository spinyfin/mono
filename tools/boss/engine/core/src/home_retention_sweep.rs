//! Periodic reclaim of Boss-owned per-run driver homes across all harnesses
//! in a single `work_executions` scan.
//!
//! Each harness entry in [`HARNESS_RETENTION_SPECS`] declares its policy
//! bounds, env overrides, runtime-state home extractor, root-containment
//! safety check, optional transcript-preservation predicate, and optional
//! pre-delete/removal hooks. Interactive provider homes (`~/.codex`,
//! `~/.grok`, `~/.gemini`, `~/.kiro`, etc.) are never scanned, live
//! (non-terminal) executions are never reclaimed, and only paths recorded on
//! `work_executions.driver_runtime_state` are candidates.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use boss_engine_driver::agy::{AgyRuntimeState, assert_agy_home_safe_to_delete, contains_agy_transcripts};
use boss_engine_driver::codex::assert_codex_home_safe_to_delete;
use boss_engine_driver::grok::{GrokRuntimeState, assert_grok_home_safe_to_delete};
use boss_engine_driver::kiro::{KiroRuntimeState, assert_kiro_home_safe_to_delete};
use boss_engine_driver::opencode::{OPENROUTER_PROFILE, OpencodeRuntimeState, home as opencode_home};
use boss_engine_driver::{HARNESS_AGY, HARNESS_CODEX, HARNESS_GROK, HARNESS_KIRO, HARNESS_OPENCODE};
use boss_engine_driver_home_retention::{
    OwnedHome, PathHook, RetentionPolicy, directory_size_bytes, execute_reclaim_with,
};
use boss_protocol::{DriverRuntimeState, WorkExecution};

use crate::work::WorkDb;

/// How often the single-pass retention sweep runs.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Default retention window for terminal driver homes across all harnesses.
pub use boss_engine_storage_values::retention_defaults::home::DEFAULT_MAX_AGE_DAYS;

/// Default total-bytes backstop across retained terminal homes per harness.
pub use boss_engine_storage_values::retention_defaults::home::DEFAULT_MAX_TOTAL_BYTES;

/// Per-harness retention specification.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct HarnessRetentionSpec {
    pub harness: &'static str,
    pub display_label: &'static str,
    pub default_max_age_days: u64,
    pub default_max_total_bytes: u64,
    pub age_days_env: &'static str,
    pub max_bytes_env: &'static str,
    pub backfill_transcript_paths: bool,
    pub skip_unsafe_before_plan: bool,
    pub extract_home: fn(&DriverRuntimeState) -> Option<PathBuf>,
    pub assert_safe_to_delete: fn(&Path) -> anyhow::Result<()>,
    pub protect_for_transcripts: Option<fn(&Path) -> bool>,
    pub pre_delete: Option<fn(&DriverRuntimeState) -> anyhow::Result<()>>,
    pub remove_dir: Option<fn(&Path) -> anyhow::Result<()>>,
}

impl HarnessRetentionSpec {
    pub fn policy_from_env(&self) -> RetentionPolicy {
        RetentionPolicy::from_env(
            self.age_days_env,
            self.max_bytes_env,
            self.default_max_age_days,
            self.default_max_total_bytes,
        )
    }
}

fn parent_container(path: PathBuf) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(path.parent().map(Path::to_path_buf).unwrap_or(path))
}

fn extract_grok_container(state: &DriverRuntimeState) -> Option<PathBuf> {
    parent_container(GrokRuntimeState::from_driver_runtime_state(state).ok()?.grok_home)
}

fn extract_agy_container(state: &DriverRuntimeState) -> Option<PathBuf> {
    parent_container(AgyRuntimeState::from_driver_runtime_state(state).ok()?.process_home)
}

fn extract_opencode_home(state: &DriverRuntimeState) -> Option<PathBuf> {
    let path = OpencodeRuntimeState::from_driver_runtime_state(state)
        .ok()?
        .opencode_home;
    (!path.as_os_str().is_empty()).then_some(path)
}

fn extract_kiro_container(state: &DriverRuntimeState) -> Option<PathBuf> {
    let path = KiroRuntimeState::from_driver_runtime_state(state).ok()?.container_dir;
    (!path.as_os_str().is_empty()).then_some(path)
}

fn opencode_pre_delete(state: &DriverRuntimeState) -> anyhow::Result<()> {
    let runtime = OpencodeRuntimeState::from_driver_runtime_state(state)?;
    // Removes bedrock-token (when present) and socket artifacts.
    opencode_home::teardown(&runtime)?;
    // Also remove OpenRouter's credential file since OpencodeRuntimeState
    // does not distinguish Bedrock vs OpenRouter runs.
    let openrouter_key = runtime.opencode_home.join(OPENROUTER_PROFILE.credential_filename);
    match std::fs::remove_file(openrouter_key) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Canonical retention specifications for every harness that provisions
/// per-run homes under a Boss-owned temporary root.
pub const HARNESS_RETENTION_SPECS: &[HarnessRetentionSpec] = &[
    HarnessRetentionSpec {
        harness: HARNESS_CODEX,
        display_label: "Codex",
        default_max_age_days: DEFAULT_MAX_AGE_DAYS,
        default_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        age_days_env: "BOSS_CODEX_HOME_RETENTION_DAYS",
        max_bytes_env: "BOSS_CODEX_HOME_MAX_BYTES",
        backfill_transcript_paths: true,
        skip_unsafe_before_plan: false,
        // Covers both Codex `codex_home` and Claude `initial_prompt_home`.
        extract_home: boss_engine_driver::initial_prompt::owned_home_from_runtime_state,
        assert_safe_to_delete: assert_codex_home_safe_to_delete,
        protect_for_transcripts: None,
        pre_delete: None,
        remove_dir: None,
    },
    HarnessRetentionSpec {
        harness: HARNESS_GROK,
        display_label: "Grok",
        default_max_age_days: DEFAULT_MAX_AGE_DAYS,
        default_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        age_days_env: "BOSS_GROK_HOME_RETENTION_DAYS",
        max_bytes_env: "BOSS_GROK_HOME_MAX_BYTES",
        backfill_transcript_paths: true,
        skip_unsafe_before_plan: false,
        extract_home: extract_grok_container,
        assert_safe_to_delete: assert_grok_home_safe_to_delete,
        protect_for_transcripts: None,
        pre_delete: None,
        remove_dir: None,
    },
    HarnessRetentionSpec {
        harness: HARNESS_AGY,
        display_label: HARNESS_AGY,
        default_max_age_days: DEFAULT_MAX_AGE_DAYS,
        default_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        age_days_env: "BOSS_AGY_HOME_RETENTION_DAYS",
        max_bytes_env: "BOSS_AGY_HOME_MAX_BYTES",
        backfill_transcript_paths: true,
        skip_unsafe_before_plan: false,
        extract_home: extract_agy_container,
        assert_safe_to_delete: assert_agy_home_safe_to_delete,
        protect_for_transcripts: Some(contains_agy_transcripts),
        pre_delete: None,
        remove_dir: None,
    },
    HarnessRetentionSpec {
        harness: HARNESS_OPENCODE,
        display_label: "opencode",
        default_max_age_days: DEFAULT_MAX_AGE_DAYS,
        default_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        age_days_env: "BOSS_OPENCODE_HOME_RETENTION_DAYS",
        max_bytes_env: "BOSS_OPENCODE_HOME_MAX_BYTES",
        backfill_transcript_paths: false,
        skip_unsafe_before_plan: true,
        extract_home: extract_opencode_home,
        assert_safe_to_delete: opencode_home::assert_safe_to_delete,
        protect_for_transcripts: None,
        pre_delete: Some(opencode_pre_delete),
        remove_dir: Some(opencode_home::reclaim),
    },
    HarnessRetentionSpec {
        harness: HARNESS_KIRO,
        display_label: "Kiro",
        default_max_age_days: DEFAULT_MAX_AGE_DAYS,
        default_max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        age_days_env: "BOSS_KIRO_HOME_RETENTION_DAYS",
        max_bytes_env: "BOSS_KIRO_HOME_MAX_BYTES",
        backfill_transcript_paths: false,
        skip_unsafe_before_plan: false,
        extract_home: extract_kiro_container,
        assert_safe_to_delete: assert_kiro_home_safe_to_delete,
        protect_for_transcripts: None,
        pre_delete: None,
        remove_dir: None,
    },
];

pub fn spec_for_harness(harness: &str) -> Option<&'static HarnessRetentionSpec> {
    HARNESS_RETENTION_SPECS.iter().find(|spec| spec.harness == harness)
}

/// Counts from one retention pass (either a single harness or aggregated
/// across all harnesses).
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, bon::Builder)]
pub struct HomeRetentionSweepOutcome {
    #[builder(default)]
    pub scanned: u64,
    #[builder(default)]
    pub deleted: u64,
    #[builder(default)]
    pub deleted_bytes: u64,
    #[builder(default)]
    pub skipped_live: u64,
    #[builder(default)]
    pub kept_in_policy: u64,
    #[builder(default)]
    pub errors: u64,
    #[builder(default)]
    pub already_absent: u64,
    #[builder(default)]
    pub kept_for_transcripts: u64,
    #[builder(default)]
    pub kept_for_transcripts_bytes: u64,
}

impl HomeRetentionSweepOutcome {
    fn accumulate(&mut self, other: &Self) {
        self.scanned += other.scanned;
        self.deleted += other.deleted;
        self.deleted_bytes += other.deleted_bytes;
        self.skipped_live += other.skipped_live;
        self.kept_in_policy += other.kept_in_policy;
        self.errors += other.errors;
        self.already_absent += other.already_absent;
        self.kept_for_transcripts += other.kept_for_transcripts;
        self.kept_for_transcripts_bytes += other.kept_for_transcripts_bytes;
    }
}

impl crate::sweep_loop::SweepOutcome for HomeRetentionSweepOutcome {
    fn has_activity(&self) -> bool {
        self.deleted > 0 || self.errors > 0 || self.kept_for_transcripts > 0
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
            kept_for_transcripts = self.kept_for_transcripts,
            kept_for_transcripts_bytes = self.kept_for_transcripts_bytes,
            "home retention sweep: reclaimed Boss-owned driver homes past policy",
        );
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
pub fn spawn_loop(work_db: Arc<WorkDb>, interval: Duration) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        async move { crate::retention_pass::run_serialized(run_one_pass(work_db.as_ref(), false)).await }
    })
}

/// Run a single reclaim pass across all harnesses using a single
/// `work_executions` read and each harness's env-configured policy.
pub async fn run_one_pass(work_db: &WorkDb, dry_run: bool) -> HomeRetentionSweepOutcome {
    // Rewrite legacy pointers into per-run homes before any home is deleted.
    work_db.apply_durable_transcript_path_backfill();

    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let executions = match work_db.list_executions_with_driver_runtime_state() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                error = %format!("{err:#}"),
                "home retention sweep: failed to list executions with runtime state; skipping"
            );
            return HomeRetentionSweepOutcome::default();
        }
    };

    let mut total = HomeRetentionSweepOutcome::default();
    for spec in HARNESS_RETENTION_SPECS {
        if spec.harness == HARNESS_KIRO && !kiro_home_retention_enabled(work_db) {
            continue;
        }
        let policy = spec.policy_from_env();
        let outcome = run_spec_over_executions(spec, &executions, now_epoch, &policy, dry_run);
        if outcome.deleted > 0 || outcome.errors > 0 || outcome.kept_for_transcripts > 0 {
            tracing::info!(
                harness = spec.harness,
                scanned = outcome.scanned,
                deleted = outcome.deleted,
                already_absent = outcome.already_absent,
                deleted_bytes = outcome.deleted_bytes,
                skipped_live = outcome.skipped_live,
                kept_in_policy = outcome.kept_in_policy,
                errors = outcome.errors,
                kept_for_transcripts = outcome.kept_for_transcripts,
                kept_for_transcripts_bytes = outcome.kept_for_transcripts_bytes,
                "home retention sweep: harness pass finished",
            );
        }
        total.accumulate(&outcome);
    }
    total
}

/// Read the runtime switch on each automatic pass without writing a sidecar.
fn kiro_home_retention_enabled(work_db: &WorkDb) -> bool {
    use crate::feature_flags::FeatureFlagsStore;
    use boss_feature_flags::KIRO_HOME_RETENTION_FLAG;

    let Some(root) = work_db.path().parent().filter(|parent| !parent.as_os_str().is_empty()) else {
        return FeatureFlagsStore::new(PathBuf::new()).is_enabled(KIRO_HOME_RETENTION_FLAG);
    };
    FeatureFlagsStore::new(FeatureFlagsStore::default_path(root)).peek_enabled(KIRO_HOME_RETENTION_FLAG)
}

/// Run a single reclaim pass for one harness with an explicit policy
/// (`bossctl` and targeted tests).
pub async fn run_harness_pass_with_policy(
    work_db: &WorkDb,
    spec: &HarnessRetentionSpec,
    policy: &RetentionPolicy,
    dry_run: bool,
) -> HomeRetentionSweepOutcome {
    if spec.backfill_transcript_paths {
        work_db.apply_durable_transcript_path_backfill();
    }
    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let executions = match work_db.list_executions_with_driver_runtime_state() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                harness = spec.harness,
                error = %format!("{err:#}"),
                "home retention sweep: failed to list executions with runtime state; skipping"
            );
            return HomeRetentionSweepOutcome::default();
        }
    };
    run_spec_over_executions(spec, &executions, now_epoch, policy, dry_run)
}

fn run_spec_over_executions(
    spec: &HarnessRetentionSpec,
    executions: &[WorkExecution],
    now_epoch: i64,
    policy: &RetentionPolicy,
    dry_run: bool,
) -> HomeRetentionSweepOutcome {
    let mut homes = Vec::new();
    let mut states: HashMap<PathBuf, &DriverRuntimeState> = HashMap::new();
    for execution in executions {
        let Some(state) = execution.driver_runtime_state.as_ref() else {
            continue;
        };
        let Some(path) = (spec.extract_home)(state) else {
            continue;
        };
        if spec.skip_unsafe_before_plan
            && let Err(error) = (spec.assert_safe_to_delete)(&path)
        {
            tracing::warn!(
                harness = spec.harness,
                %error,
                execution_id = %execution.id,
                path = %path.display(),
                "home retention sweep skipped an unsafe recorded home"
            );
            continue;
        }
        let age_anchor_epoch = execution
            .finished_epoch()
            .or_else(|| execution.created_epoch())
            .unwrap_or(now_epoch);
        homes.push(OwnedHome {
            size_bytes: directory_size_bytes(&path),
            path: path.clone(),
            execution_id: execution.id.clone(),
            is_live: !execution.status.is_terminal(),
            age_anchor_epoch,
        });
        if spec.pre_delete.is_some() {
            states.insert(path, state);
        }
    }

    if homes.is_empty() {
        return HomeRetentionSweepOutcome::default();
    }

    let protect = spec
        .protect_for_transcripts
        .as_ref()
        .map(|f| f as &dyn Fn(&Path) -> bool);
    let remove_closure = |path: &Path| -> anyhow::Result<()> {
        if let Some(pre_delete) = spec.pre_delete
            && let Some(state) = states.get(path)
        {
            pre_delete(state)?;
        }
        match spec.remove_dir {
            Some(remove_dir) => remove_dir(path),
            None => std::fs::remove_dir_all(path).map_err(anyhow::Error::from),
        }
    };
    let remove = (spec.pre_delete.is_some() || spec.remove_dir.is_some()).then_some(&remove_closure as &PathHook<'_>);

    match execute_reclaim_with(
        &homes,
        now_epoch,
        policy,
        dry_run,
        &spec.assert_safe_to_delete,
        protect,
        remove,
    ) {
        Ok(report) => {
            for error in &report.errors {
                tracing::warn!(
                    harness = spec.harness,
                    %error,
                    "home retention sweep: failed to reclaim a recorded root"
                );
            }
            HomeRetentionSweepOutcome {
                scanned: report.scanned as u64,
                deleted: report.deleted.len() as u64,
                already_absent: report.already_absent.len() as u64,
                deleted_bytes: report.deleted_bytes,
                skipped_live: report.skipped_live as u64,
                kept_in_policy: report.kept_in_policy as u64,
                errors: report.errors.len() as u64,
                kept_for_transcripts: report.kept_for_transcripts as u64,
                kept_for_transcripts_bytes: report.kept_for_transcripts_bytes,
            }
        }
        Err(err) => {
            tracing::warn!(
                harness = spec.harness,
                error = %format!("{err:#}"),
                "home retention sweep: execute_reclaim failed; skipping this pass"
            );
            HomeRetentionSweepOutcome::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use crate::work::CreateChoreInput;
    use boss_engine_driver::agy::AgyRuntimeState;
    use boss_engine_driver::codex::CodexRuntimeState;
    use boss_engine_driver::grok::GrokRuntimeState;
    use boss_engine_driver::kiro::KiroRuntimeState;
    use boss_engine_driver::opencode::{BEDROCK_PROFILE, OPENROUTER_PROFILE, OpencodeRuntimeState};
    use boss_engine_driver::transcript_store::{durable_sessions_dir, provision_durable_sessions};
    use boss_work_db::WorkDbTestCreators;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    const DAY: i64 = 24 * 60 * 60;

    fn now_epoch() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn run_async<F: std::future::Future<Output = T>, T>(future: F) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn new_chore(db: &WorkDb, product_id: &str, name: &str) -> String {
        db.create_chore(
            CreateChoreInput::builder()
                .product_id(product_id.to_owned())
                .name(name.to_owned())
                .build(),
        )
        .unwrap()
        .id
    }

    fn seed_execution(
        db: &WorkDb,
        work_item_id: &str,
        status: &str,
        finished_at: i64,
        state: &DriverRuntimeState,
    ) -> String {
        let execution = db
            .request_execution(
                boss_protocol::RequestExecutionInput::builder()
                    .work_item_id(work_item_id)
                    .build(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = ?2, finished_at = ?3, created_at = ?3 WHERE id = ?1",
                rusqlite::params![execution.id, status, finished_at.to_string()],
            )
            .unwrap();
        db.set_driver_runtime_state(&execution.id, Some(state)).unwrap();
        execution.id
    }

    fn codex_state(home: &Path) -> DriverRuntimeState {
        CodexRuntimeState {
            codex_home: home.to_path_buf(),
            auth_source_path: PathBuf::from("/tmp/source-auth.json"),
            auth_fingerprint: "fp".into(),
            auth_policy: "SnapshotWithRefreshAdoption".into(),
        }
        .to_driver_runtime_state()
    }

    fn grok_state(grok_home: &Path) -> DriverRuntimeState {
        GrokRuntimeState::builder()
            .grok_home(grok_home.to_path_buf())
            .process_home(grok_home.with_file_name("process-home"))
            .auth_source_path(PathBuf::from("/tmp/source-auth.json"))
            .session_id("11111111-1111-4111-8111-111111111111")
            .workspace_path(PathBuf::from("/tmp/ws"))
            .build()
            .to_driver_runtime_state()
    }

    fn agy_state(process_home: &Path) -> DriverRuntimeState {
        let container = process_home.parent().unwrap_or(process_home);
        AgyRuntimeState::builder()
            .process_home(process_home.to_path_buf())
            .control_dir(container.join("control"))
            .session_settings_path(container.join("control/session-settings.json"))
            .log_file(container.join("control/agy.log"))
            .workspace_path(PathBuf::from("/tmp/ws"))
            .agy_binary(PathBuf::from("/tmp/agy"))
            .build()
            .to_driver_runtime_state()
    }

    fn kiro_state(run_id: &str, container: &Path) -> DriverRuntimeState {
        KiroRuntimeState::builder()
            .run_id(run_id)
            .container_dir(container.to_path_buf())
            .process_home(container.join("process-home"))
            .kiro_home(container.join("kiro-home"))
            .control_dir(container.join("control"))
            .dump_dir(container.join("dump"))
            .runtime_dir(container.join("runtime"))
            .tmp_dir(container.join("tmp"))
            .workspace_path(PathBuf::from("/tmp/ws"))
            .binary_identity(boss_engine_driver::kiro::KiroBinaryIdentity {
                executable_path: PathBuf::from("/tmp/kiro-cli"),
                cli_version: "3.8.1".into(),
                sha256: "0".repeat(64),
                size_bytes: 0,
            })
            .build()
            .to_driver_runtime_state()
    }

    fn write_agy_container(container: &Path) {
        std::fs::create_dir_all(container.join("process-home/.gemini/antigravity-cli/brain")).unwrap();
        std::fs::create_dir_all(container.join("process-home/.gemini/antigravity-cli/conversations")).unwrap();
        std::fs::create_dir_all(container.join("control")).unwrap();
        std::fs::create_dir_all(container.join("rules-root/.agents/rules")).unwrap();
        std::fs::write(
            container.join("process-home/.gemini/antigravity-cli/conversation_summaries.db"),
            "sqlite",
        )
        .unwrap();
        std::fs::write(container.join("process-home/.gemini/antigravity-cli/marker"), "x").unwrap();
    }

    fn default_policy() -> RetentionPolicy {
        RetentionPolicy::new(Duration::from_secs(DEFAULT_MAX_AGE_DAYS * DAY as u64), u64::MAX)
    }

    #[test]
    fn env_var_names_override_every_harness_policy() {
        // Hold the shared test lock so env mutations never race other tests.
        let _guard = boss_engine_driver::grok::GROK_HOMES_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for spec in HARNESS_RETENTION_SPECS {
            let prior_days = std::env::var_os(spec.age_days_env);
            let prior_bytes = std::env::var_os(spec.max_bytes_env);
            // SAFETY: serialized by GROK_HOMES_ENV_TEST_LOCK.
            unsafe {
                std::env::set_var(spec.age_days_env, "3");
                std::env::set_var(spec.max_bytes_env, "1024");
            }
            let policy = spec.policy_from_env();
            assert_eq!(policy.max_age, Duration::from_secs(3 * DAY as u64), "{}", spec.harness);
            assert_eq!(policy.max_total_bytes, 1024, "{}", spec.harness);
            unsafe {
                match prior_days {
                    Some(v) => std::env::set_var(spec.age_days_env, v),
                    None => std::env::remove_var(spec.age_days_env),
                }
                match prior_bytes {
                    Some(v) => std::env::set_var(spec.max_bytes_env, v),
                    None => std::env::remove_var(spec.max_bytes_env),
                }
            }
        }
    }

    #[tokio::test]
    async fn sweep_is_noop_without_runtime_state_and_skips_unknown_payloads() {
        let (_dir, db) = open_db();
        assert_eq!(run_one_pass(&db, false).await, HomeRetentionSweepOutcome::default());

        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "other");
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

    #[test]
    fn codex_and_claude_sweep_reclaims_only_recorded_terminal_roots_and_backfills() {
        let tmp = tempfile::tempdir().unwrap();
        let homes_root = tmp.path().join("boss-codex-homes");
        let transcripts = tmp.path().join("executions");
        std::fs::create_dir_all(&homes_root).unwrap();
        let _homes = boss_engine_driver::test_support::codex_homes_override(&homes_root);
        let _store = boss_engine_driver::test_support::transcript_store_override(&transcripts);

        run_async(async {
            let (_dir, db) = open_db();
            let product_id = create_test_product_with_repo(&db, "p", Some("https://github.com/test/repo")).id;
            let now = now_epoch();
            let spec = spec_for_harness(HARNESS_CODEX).unwrap();

            let old_home = homes_root.join("old-run");
            let live_home = homes_root.join("live-run");
            let recent_home = homes_root.join("recent-run");
            let orphan = homes_root.join("orphan-unrecorded");
            for p in [&old_home, &live_home, &recent_home, &orphan] {
                std::fs::create_dir_all(p.join("sessions")).unwrap();
                std::fs::write(p.join("marker"), "x").unwrap();
            }
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "old"),
                "completed",
                now - 40 * DAY,
                &codex_state(&old_home),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "live"),
                "running",
                now - 40 * DAY,
                &codex_state(&live_home),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "recent"),
                "completed",
                now - 60,
                &codex_state(&recent_home),
            );

            // Backfill case: durable transcript survives home reclaim.
            let bf_exec = db
                .request_execution(
                    boss_protocol::RequestExecutionInput::builder()
                        .work_item_id(new_chore(&db, &product_id, "backfill"))
                        .build(),
                )
                .unwrap();
            let (bf_exec, _run) = db
                .start_execution_run(
                    &bf_exec.id,
                    "worker-1",
                    "mono",
                    "lease-1",
                    "mono-agent-001",
                    "/tmp/mono-agent-001",
                )
                .unwrap();
            let bf_home = boss_engine_driver::codex::codex_home_for_run(&bf_exec.id).unwrap();
            std::fs::create_dir_all(&bf_home).unwrap();
            provision_durable_sessions(&bf_home, "codex", &bf_exec.id).unwrap();
            let stamped = bf_home.join("sessions/2026/09/04/rollout.jsonl");
            std::fs::create_dir_all(stamped.parent().unwrap()).unwrap();
            std::fs::write(&stamped, "{\"session\":\"legacy\"}\n").unwrap();
            db.set_run_transcript_path_if_unset(&bf_exec.id, stamped.to_str().unwrap())
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status='completed', finished_at=?2, created_at=?2 WHERE id=?1",
                    rusqlite::params![bf_exec.id, (now - 40 * DAY).to_string()],
                )
                .unwrap();
            db.set_driver_runtime_state(&bf_exec.id, Some(&codex_state(&bf_home)))
                .unwrap();

            // Claude initial_prompt_home rows share the Codex retention spec.
            let mut claude_homes = Vec::new();
            for (name, status) in [("claude-old", "completed"), ("claude-live", "running")] {
                let ws = tempfile::tempdir().unwrap();
                let runtime = crate::driver::AgentDriver::provision_workspace(
                    &crate::driver::ClaudeDriver,
                    ws.path(),
                    "private retained brief",
                    name,
                )
                .await
                .unwrap()
                .unwrap();
                let home = PathBuf::from(runtime.as_value()["initial_prompt_home"].as_str().unwrap());
                seed_execution(
                    &db,
                    &new_chore(&db, &product_id, name),
                    status,
                    now - 40 * DAY,
                    &runtime,
                );
                claude_homes.push(home);
            }

            // Outside-root recorded home is refused with an error.
            let outside = tempfile::tempdir().unwrap();
            let rogue = outside.path().join("rogue");
            std::fs::create_dir_all(&rogue).unwrap();
            std::fs::write(rogue.join("marker"), "keep").unwrap();
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "rogue"),
                "completed",
                now - 40 * DAY,
                &codex_state(&rogue),
            );

            let policy = default_policy();
            let outcome = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome.errors, 1, "{outcome:?}");
            assert_eq!(outcome.deleted, 3, "{outcome:?}");
            assert_eq!(outcome.skipped_live, 2, "{outcome:?}");
            assert!(!old_home.exists());
            assert!(!bf_home.exists());
            assert!(!claude_homes[0].exists());
            assert!(live_home.join("marker").is_file());
            assert!(recent_home.join("marker").is_file());
            assert!(orphan.join("marker").is_file());
            assert!(rogue.join("marker").is_file());
            assert_eq!(
                std::fs::read_to_string(claude_homes[1].join("initial-prompt.txt")).unwrap(),
                "private retained brief"
            );

            let stored = db.transcript_path_for_execution(&bf_exec.id).unwrap().unwrap();
            let expected = durable_sessions_dir(&transcripts, "codex", &bf_exec.id)
                .unwrap()
                .join("2026/09/04/rollout.jsonl");
            assert_eq!(
                std::fs::canonicalize(&stored).unwrap(),
                std::fs::canonicalize(&expected).unwrap()
            );
            assert_eq!(std::fs::read_to_string(&stored).unwrap(), "{\"session\":\"legacy\"}\n");

            // Idempotent second pass reports already_absent for the 3 deleted roots.
            let outcome2 = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome2.already_absent, 3, "{outcome2:?}");
            assert_eq!(outcome2.deleted, 0, "{outcome2:?}");
        });
    }

    #[test]
    fn grok_sweep_reclaims_containers_protects_safety_and_preserves_transcripts() {
        let tmp = tempfile::tempdir().unwrap();
        let homes_root = tmp.path().join("boss-grok-homes");
        let transcripts = tmp.path().join("executions");
        std::fs::create_dir_all(&homes_root).unwrap();
        let _homes = boss_engine_driver::test_support::grok_homes_override(&homes_root);
        let _store = boss_engine_driver::test_support::transcript_store_override(&transcripts);

        run_async(async {
            let (_dir, db) = open_db();
            let product_id = create_test_product_with_repo(&db, "p", Some("https://github.com/test/repo")).id;
            let now = now_epoch();
            let spec = spec_for_harness(HARNESS_GROK).unwrap();

            let old_c = homes_root.join("old-run");
            let live_c = homes_root.join("live-run");
            let recent_c = homes_root.join("recent-run");
            let orphan = homes_root.join("orphan-unrecorded");
            for c in [&old_c, &live_c, &recent_c] {
                std::fs::create_dir_all(c.join("grok-home/sessions")).unwrap();
                std::fs::create_dir_all(c.join("process-home")).unwrap();
                std::fs::write(c.join("grok-home/marker"), "x").unwrap();
            }
            std::fs::create_dir_all(&orphan).unwrap();
            std::fs::write(orphan.join("marker"), "y").unwrap();

            seed_execution(
                &db,
                &new_chore(&db, &product_id, "old"),
                "completed",
                now - 40 * DAY,
                &grok_state(&old_c.join("grok-home")),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "live"),
                "running",
                now - 40 * DAY,
                &grok_state(&live_c.join("grok-home")),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "recent"),
                "completed",
                now - 60,
                &grok_state(&recent_c.join("grok-home")),
            );

            // Live recorded + backfilled durable transcripts both survive container reclaim.
            let tx_exec = db
                .request_execution(
                    boss_protocol::RequestExecutionInput::builder()
                        .work_item_id(new_chore(&db, &product_id, "grok-tx"))
                        .build(),
                )
                .unwrap();
            let (tx_exec, _run) = db
                .start_execution_run(
                    &tx_exec.id,
                    "worker-1",
                    "mono",
                    "lease-1",
                    "mono-agent-001",
                    "/tmp/mono-agent-001",
                )
                .unwrap();
            let grok_home = boss_engine_driver::grok::grok_home_for_run(&tx_exec.id).unwrap();
            std::fs::create_dir_all(&grok_home).unwrap();
            std::fs::create_dir_all(grok_home.with_file_name("process-home")).unwrap();
            provision_durable_sessions(&grok_home, "grok", &tx_exec.id).unwrap();
            let stamped = grok_home.join("sessions/%2Ftmp%2Fws/sess-1/updates.jsonl");
            std::fs::create_dir_all(stamped.parent().unwrap()).unwrap();
            std::fs::write(&stamped, "{\"session\":\"live\"}\n").unwrap();
            db.set_run_transcript_path_if_unset(&tx_exec.id, stamped.to_str().unwrap())
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET status='completed', finished_at=?2, created_at=?2 WHERE id=?1",
                    rusqlite::params![tx_exec.id, (now - 40 * DAY).to_string()],
                )
                .unwrap();
            db.set_driver_runtime_state(&tx_exec.id, Some(&grok_state(&grok_home)))
                .unwrap();

            // Outside-root container is refused with an error.
            let outside = tempfile::tempdir().unwrap();
            let rogue = outside.path().join("rogue-run");
            std::fs::create_dir_all(rogue.join("grok-home")).unwrap();
            std::fs::write(rogue.join("marker"), "keep").unwrap();
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "rogue"),
                "completed",
                now - 40 * DAY,
                &grok_state(&rogue.join("grok-home")),
            );

            let policy = default_policy();
            let outcome = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome.errors, 1, "{outcome:?}");
            assert_eq!(outcome.deleted, 2, "{outcome:?}");
            assert_eq!(outcome.skipped_live, 1, "{outcome:?}");
            assert!(!old_c.exists());
            assert!(!grok_home.exists());
            assert!(live_c.join("grok-home/marker").is_file());
            assert!(recent_c.join("grok-home/marker").is_file());
            assert!(orphan.join("marker").is_file());
            assert!(rogue.join("marker").is_file());

            let stored = db.transcript_path_for_execution(&tx_exec.id).unwrap().unwrap();
            let expected = durable_sessions_dir(&transcripts, "grok", &tx_exec.id)
                .unwrap()
                .join("%2Ftmp%2Fws/sess-1/updates.jsonl");
            assert_eq!(
                std::fs::canonicalize(&stored).unwrap(),
                std::fs::canonicalize(&expected).unwrap()
            );
            assert_eq!(std::fs::read_to_string(&stored).unwrap(), "{\"session\":\"live\"}\n");

            let outcome2 = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome2.already_absent, 2, "{outcome2:?}");
            assert_eq!(outcome2.deleted, 0, "{outcome2:?}");
        });
    }

    #[test]
    fn agy_retention_preserves_transcripts_under_age_and_byte_pressure() {
        let tmp = tempfile::tempdir().unwrap();
        for components in boss_engine_driver::agy::AGY_TRANSCRIPT_PATHS {
            let subtree = components.last().unwrap();
            for policy in [
                RetentionPolicy::new(Duration::ZERO, u64::MAX),
                RetentionPolicy::new(Duration::from_secs(u64::MAX), 0),
            ] {
                let container = tmp.path().join(subtree);
                write_agy_container(&container);
                let transcript = components
                    .iter()
                    .fold(container.clone(), |path, part| path.join(part))
                    .join("conversation.jsonl");
                std::fs::write(&transcript, "conversation evidence").unwrap();
                let homes = [OwnedHome {
                    path: container.clone(),
                    execution_id: "terminal-run".into(),
                    is_live: false,
                    age_anchor_epoch: 0,
                    size_bytes: directory_size_bytes(&container),
                }];
                let report = execute_reclaim_with(
                    &homes,
                    now_epoch(),
                    &policy,
                    false,
                    &|_| Ok(()),
                    Some(&contains_agy_transcripts),
                    None,
                )
                .unwrap();
                assert!(report.deleted.is_empty(), "{report:?}");
                assert!(report.errors.is_empty(), "{report:?}");
                assert_eq!(report.kept_for_transcripts, 1);
                assert_eq!(report.kept_for_transcripts_bytes, homes[0].size_bytes);
                assert_eq!(std::fs::read_to_string(&transcript).unwrap(), "conversation evidence");
                std::fs::remove_dir_all(&container).unwrap();
            }
        }
    }

    #[test]
    fn agy_sweep_reclaims_safely_and_protects_transcripts_and_outside_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let homes_root = tmp.path().join("boss-agy-homes");
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(&homes_root).unwrap();
        let _homes = boss_engine_driver::test_support::agy_homes_override(&homes_root);

        run_async(async {
            let (_dir, db) = open_db();
            let product_id = create_test_product_with_repo(&db, "p", Some("https://github.com/test/repo")).id;
            let now = now_epoch();
            let spec = spec_for_harness(HARNESS_AGY).unwrap();

            let old_c = homes_root.join("old-run");
            let live_c = homes_root.join("live-run");
            let recent_c = homes_root.join("recent-run");
            let protected_c = homes_root.join("transcript-run");
            let orphan = homes_root.join("orphan-unrecorded");
            let rogue = outside.path().join("rogue-run");
            for c in [&old_c, &live_c, &recent_c, &protected_c, &rogue] {
                write_agy_container(c);
            }
            std::fs::create_dir_all(&orphan).unwrap();
            std::fs::write(orphan.join("marker"), "y").unwrap();
            let tx_path = boss_engine_driver::agy::AGY_TRANSCRIPT_PATHS[0]
                .iter()
                .fold(protected_c.clone(), |p, part| p.join(part))
                .join("conversation.jsonl");
            std::fs::write(&tx_path, "conversation evidence").unwrap();
            let protected_bytes = directory_size_bytes(&protected_c);

            seed_execution(
                &db,
                &new_chore(&db, &product_id, "old"),
                "completed",
                now - 40 * DAY,
                &agy_state(&old_c.join("process-home")),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "live"),
                "running",
                now - 40 * DAY,
                &agy_state(&live_c.join("process-home")),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "recent"),
                "completed",
                now - 60,
                &agy_state(&recent_c.join("process-home")),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "tx"),
                "completed",
                0,
                &agy_state(&protected_c.join("process-home")),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "rogue"),
                "completed",
                now - 40 * DAY,
                &agy_state(&rogue.join("process-home")),
            );

            let policy = default_policy();
            let outcome = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome.errors, 1, "{outcome:?}");
            assert_eq!(outcome.deleted, 1, "{outcome:?}");
            assert_eq!(outcome.skipped_live, 1, "{outcome:?}");
            assert_eq!(outcome.kept_for_transcripts, 1);
            assert_eq!(outcome.kept_for_transcripts_bytes, protected_bytes);
            assert!(crate::sweep_loop::SweepOutcome::has_activity(
                &HomeRetentionSweepOutcome::builder().kept_for_transcripts(1).build()
            ));
            assert!(!old_c.exists());
            assert!(tx_path.is_file());
            assert!(live_c.join("process-home/.gemini/antigravity-cli/marker").is_file());
            assert!(recent_c.join("process-home/.gemini/antigravity-cli/marker").is_file());
            assert!(orphan.join("marker").is_file());
            assert!(rogue.is_dir());

            let outcome2 = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome2.already_absent, 1);
            assert_eq!(outcome2.kept_for_transcripts, 1);
            assert_eq!(outcome2.kept_for_transcripts_bytes, protected_bytes);
            assert_eq!(outcome2.kept_in_policy, 1);
            assert_eq!(outcome2.deleted, 0);
        });
    }

    #[test]
    fn prune_keeps_agy_pointers_until_containers_are_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("homes");
        std::fs::create_dir_all(&root).unwrap();
        let _guard = boss_engine_driver::test_support::agy_homes_override(&root);
        let spec = spec_for_harness(HARNESS_AGY).unwrap();
        run_async(async {
            let (_dir, db) = open_db();
            let product = create_test_product_with_repo(&db, "retention", Some("https://github.com/test/repo")).id;
            let now = now_epoch();
            let prune_policy = crate::work::ExecutionRetentionPolicy {
                max_age_secs: 14 * DAY,
                keep_per_work_item: 0,
            };
            for scenario in ["long-window", "recent-finish", "failed-delete"] {
                let container = root.join(scenario);
                if scenario == "failed-delete" {
                    std::fs::write(&container, "not a directory").unwrap();
                } else {
                    write_agy_container(&container);
                }
                let finished = if scenario == "recent-finish" {
                    now - 60
                } else {
                    now - 30 * DAY
                };
                let id = seed_execution(
                    &db,
                    &new_chore(&db, &product, scenario),
                    "failed",
                    finished,
                    &agy_state(&container.join("process-home")),
                );
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET created_at = ?2 WHERE id = ?1",
                        rusqlite::params![id, (now - 30 * DAY).to_string()],
                    )
                    .unwrap();
                let days = if scenario == "long-window" { 90 } else { 14 };
                let policy = RetentionPolicy::new(Duration::from_secs(days * DAY as u64), u64::MAX);
                let outcome = run_harness_pass_with_policy(&db, spec, &policy, false).await;
                assert_eq!(outcome.deleted, 0, "{scenario}");
                if scenario == "failed-delete" {
                    assert_eq!(outcome.errors, 1);
                }
                assert_eq!(
                    db.prune_terminal_executions(prune_policy, now, true).unwrap().deleted,
                    0,
                    "{scenario}"
                );
                assert_eq!(
                    db.prune_terminal_executions(prune_policy, now, false).unwrap().deleted,
                    0,
                    "{scenario}"
                );
                assert!(db.get_execution(&id).is_ok());
                if scenario == "failed-delete" {
                    std::fs::remove_file(&container).unwrap();
                    write_agy_container(&container);
                }
                let expired = RetentionPolicy::new(Duration::ZERO, u64::MAX);
                assert_eq!(
                    run_harness_pass_with_policy(&db, spec, &expired, false).await.deleted,
                    1,
                    "{scenario}"
                );
                assert_eq!(
                    db.prune_terminal_executions(prune_policy, now, false).unwrap().deleted,
                    1,
                    "{scenario}"
                );
                assert!(db.get_execution(&id).is_err());
            }
        });
    }

    #[test]
    fn opencode_sweep_covers_bedrock_and_openrouter_and_skips_unsafe_paths() {
        let (dir, db) = open_db();
        let homes_root = dir.path().join("homes");
        let transcripts = dir.path().join("executions");
        let _homes = boss_engine_driver::test_support::opencode_homes_override(&homes_root);
        let _store = boss_engine_driver::test_support::transcript_store_override(&transcripts);
        let product = create_test_product(&db);
        let spec = spec_for_harness(HARNESS_OPENCODE).unwrap();
        let now = now_epoch();

        let seed_opencode =
            |run_id: &str,
             status: &str,
             finished_at: i64,
             profile: &boss_engine_driver::opencode::OpencodeProviderProfile| {
                let path = opencode_home::home_for_run(run_id).unwrap();
                let config_dir = path.join("xdg/config/opencode");
                std::fs::create_dir_all(&config_dir).unwrap();
                std::fs::write(config_dir.join("opencode.json"), "{}").unwrap();
                std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
                std::fs::write(path.join(profile.credential_filename), "FAKE_TEST_TOKEN").unwrap();
                let sessions = provision_durable_sessions(&path, profile.transcript_namespace, run_id).unwrap();
                let journal = sessions.join("acp-journal.jsonl");
                std::fs::write(&journal, "{\"ok\":true}\n").unwrap();
                let socket = opencode_home::socket_path(&path);
                std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
                std::fs::write(&socket, "").unwrap();
                let state = OpencodeRuntimeState::builder()
                    .harness(HARNESS_OPENCODE)
                    .opencode_home(path.clone())
                    .workspace_path(dir.path().join("workspace"))
                    .socket_path(socket.clone())
                    .journal_path(journal.clone())
                    .build()
                    .to_driver_runtime_state();
                seed_execution(&db, &new_chore(&db, &product.id, run_id), status, finished_at, &state);
                (path, socket, journal)
            };

        let (br_old, br_old_sock, br_old_journal) =
            seed_opencode("bedrock-old", "completed", now - 40 * DAY, &BEDROCK_PROFILE);
        let (or_old, or_old_sock, or_old_journal) =
            seed_opencode("openrouter-old", "completed", now - 40 * DAY, &OPENROUTER_PROFILE);
        let (br_absent, br_absent_sock, br_absent_journal) =
            seed_opencode("bedrock-absent", "completed", now - 40 * DAY, &BEDROCK_PROFILE);
        let (or_absent, or_absent_sock, or_absent_journal) =
            seed_opencode("openrouter-absent", "completed", now - 40 * DAY, &OPENROUTER_PROFILE);
        for home in [&br_absent, &or_absent] {
            opencode_home::reclaim(home).unwrap();
            assert!(!home.exists());
        }
        let (br_live, _, _) = seed_opencode("bedrock-live", "running", now - 40 * DAY, &BEDROCK_PROFILE);
        let (or_live, _, _) = seed_opencode("openrouter-live", "running", now - 40 * DAY, &OPENROUTER_PROFILE);
        let orphan = homes_root.join("orphan-unrecorded");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("marker"), "keep").unwrap();

        // Escaped path outside homes root is skipped without aborting or erroring.
        let escaped = dir.path().join("outside-home");
        std::fs::create_dir_all(&escaped).unwrap();
        std::fs::write(escaped.join("bedrock-token"), "FAKE_TEST_TOKEN").unwrap();
        let escaped_state = OpencodeRuntimeState::builder()
            .harness(HARNESS_OPENCODE)
            .opencode_home(escaped.clone())
            .workspace_path(dir.path().join("workspace"))
            .socket_path(opencode_home::socket_path(&escaped))
            .journal_path(dir.path().join("durable.jsonl"))
            .build()
            .to_driver_runtime_state();
        seed_execution(
            &db,
            &new_chore(&db, &product.id, "escaped"),
            "completed",
            1,
            &escaped_state,
        );

        // Dry run touches nothing.
        let policy = default_policy();
        let dry = run_async(run_harness_pass_with_policy(&db, spec, &policy, true));
        assert_eq!(dry.deleted, 4);
        for socket in [&br_absent_sock, &or_absent_sock] {
            assert!(socket.exists());
            assert!(socket.parent().unwrap().exists());
        }
        assert!(br_old.exists() && or_old.exists());
        assert!(or_old.join(OPENROUTER_PROFILE.credential_filename).is_file());

        // Real pass removes both Bedrock and OpenRouter homes + credentials + sockets while keeping journals.
        let outcome = run_async(run_harness_pass_with_policy(&db, spec, &policy, false));
        assert_eq!(outcome.errors, 0, "{outcome:?}");
        assert_eq!(outcome.deleted, 2, "{outcome:?}");
        assert_eq!(outcome.skipped_live, 2, "{outcome:?}");
        assert_eq!(outcome.already_absent, 2, "{outcome:?}");
        for socket in [&br_absent_sock, &or_absent_sock] {
            assert!(!socket.exists());
            assert!(!socket.parent().unwrap().exists());
        }
        for journal in [&br_absent_journal, &or_absent_journal] {
            assert_eq!(std::fs::read_to_string(journal).unwrap(), "{\"ok\":true}\n");
        }
        assert!(!br_old.exists());
        assert!(!or_old.exists());
        assert!(!br_old_sock.exists());
        assert!(!or_old_sock.exists());
        assert_eq!(std::fs::read_to_string(&br_old_journal).unwrap(), "{\"ok\":true}\n");
        assert_eq!(std::fs::read_to_string(&or_old_journal).unwrap(), "{\"ok\":true}\n");
        assert!(br_live.exists());
        assert!(or_live.exists());
        assert!(orphan.join("marker").is_file());
        assert!(escaped.exists());
    }

    #[test]
    fn kiro_sweep_reclaims_containers_protects_safety_and_preserves_durable_transcripts() {
        let tmp = tempfile::tempdir().unwrap();
        let homes_root = tmp.path().join("boss-kiro-homes");
        let transcripts = tmp.path().join("executions");
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(&homes_root).unwrap();
        let _homes = boss_engine_driver::test_support::kiro_homes_override(&homes_root);
        let _store = boss_engine_driver::test_support::transcript_store_override(&transcripts);

        run_async(async {
            let (_dir, db) = open_db();
            let product_id = create_test_product_with_repo(&db, "p", Some("https://github.com/test/repo")).id;
            let now = now_epoch();
            let spec = spec_for_harness(HARNESS_KIRO).unwrap();

            let old_c = homes_root.join("old-run");
            let live_c = homes_root.join("live-run");
            let recent_c = homes_root.join("recent-run");
            let orphan = homes_root.join("orphan-unrecorded");
            let rogue = outside.path().join("rogue-run");
            for c in [&old_c, &live_c, &recent_c, &rogue] {
                std::fs::create_dir_all(c.join("kiro-home")).unwrap();
                std::fs::create_dir_all(c.join("control")).unwrap();
                std::fs::write(c.join("kiro-home/marker"), "x").unwrap();
            }
            std::fs::create_dir_all(&orphan).unwrap();
            std::fs::write(orphan.join("marker"), "y").unwrap();

            provision_durable_sessions(&old_c.join("kiro-home"), "kiro", "old-run").unwrap();
            let tx_file = durable_sessions_dir(&transcripts, "kiro", "old-run")
                .unwrap()
                .join("transcript.jsonl");
            std::fs::write(&tx_file, "{\"kiro\":true}\n").unwrap();

            seed_execution(
                &db,
                &new_chore(&db, &product_id, "old"),
                "completed",
                now - 40 * DAY,
                &kiro_state("old-run", &old_c),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "live"),
                "running",
                now - 40 * DAY,
                &kiro_state("live-run", &live_c),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "recent"),
                "completed",
                now - 60,
                &kiro_state("recent-run", &recent_c),
            );
            seed_execution(
                &db,
                &new_chore(&db, &product_id, "rogue"),
                "completed",
                now - 40 * DAY,
                &kiro_state("rogue-run", &rogue),
            );

            let policy = default_policy();
            let outcome = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome.errors, 1, "{outcome:?}");
            assert_eq!(outcome.deleted, 1, "{outcome:?}");
            assert_eq!(outcome.skipped_live, 1, "{outcome:?}");
            assert!(!old_c.exists());
            assert_eq!(std::fs::read_to_string(&tx_file).unwrap(), "{\"kiro\":true}\n");
            assert!(live_c.join("kiro-home/marker").is_file());
            assert!(recent_c.join("kiro-home/marker").is_file());
            assert!(orphan.join("marker").is_file());
            assert!(rogue.join("kiro-home/marker").is_file());

            let outcome2 = run_harness_pass_with_policy(&db, spec, &policy, false).await;
            assert_eq!(outcome2.already_absent, 1);
            assert_eq!(outcome2.deleted, 0);
        });
    }

    #[test]
    fn automatic_sweep_rereads_kiro_kill_switch_and_keeps_other_harnesses_active() {
        let (dir, db) = open_db();
        let kiro_root = dir.path().join("kiro-homes");
        let codex_root = dir.path().join("codex-homes");
        let _kiro = boss_engine_driver::test_support::kiro_homes_override(&kiro_root);
        let _codex = boss_engine_driver::test_support::codex_homes_override(&codex_root);
        let product = create_test_product(&db);
        let kiro_home = kiro_root.join("old-run");
        let codex_home = codex_root.join("old-run");
        for home in [&kiro_home, &codex_home] {
            std::fs::create_dir_all(home).unwrap();
            std::fs::write(home.join("marker"), "keep until reclaimed").unwrap();
        }
        for (name, state) in [
            ("kiro", kiro_state("old-run", &kiro_home)),
            ("codex", codex_state(&codex_home)),
        ] {
            seed_execution(
                &db,
                &new_chore(&db, &product.id, name),
                "completed",
                now_epoch() - 40 * DAY,
                &state,
            );
        }
        let flags = crate::feature_flags::FeatureFlagsStore::new(
            crate::feature_flags::FeatureFlagsStore::default_path(db.path().parent().unwrap()),
        );
        assert!(flags.is_enabled("kiro_home_retention"));
        flags.set("kiro_home_retention", false).unwrap();
        let outcome = run_async(run_one_pass(&db, false));
        assert_eq!(outcome.errors, 0, "{outcome:?}");
        assert_eq!(outcome.deleted, 1);
        assert!(kiro_home.join("marker").exists());
        assert!(!codex_home.exists());

        flags.set("kiro_home_retention", true).unwrap();
        let outcome = run_async(run_one_pass(&db, false));
        assert_eq!(outcome.errors, 0, "{outcome:?}");
        assert_eq!(outcome.deleted, 1);
        assert!(!kiro_home.exists());
    }

    #[test]
    fn single_pass_reclaims_multiple_harnesses_together() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_root = tmp.path().join("boss-codex-homes");
        let opencode_root = tmp.path().join("boss-opencode-homes");
        std::fs::create_dir_all(&codex_root).unwrap();
        std::fs::create_dir_all(&opencode_root).unwrap();
        let _codex = boss_engine_driver::test_support::codex_homes_override(&codex_root);
        let _opencode = boss_engine_driver::test_support::opencode_homes_override(&opencode_root);

        run_async(async {
            let (_dir, db) = open_db();
            let product = create_test_product(&db);
            let now = now_epoch();

            let codex_old = codex_root.join("codex-old");
            std::fs::create_dir_all(&codex_old).unwrap();
            seed_execution(
                &db,
                &new_chore(&db, &product.id, "c"),
                "completed",
                now - 40 * DAY,
                &codex_state(&codex_old),
            );

            let oc_old = opencode_root.join("oc-old");
            std::fs::create_dir_all(&oc_old).unwrap();
            std::fs::write(oc_old.join("bedrock-token"), "FAKE").unwrap();
            let oc_state = OpencodeRuntimeState::builder()
                .harness(HARNESS_OPENCODE)
                .opencode_home(oc_old.clone())
                .workspace_path(tmp.path().join("ws"))
                .socket_path(opencode_home::socket_path(&oc_old))
                .journal_path(tmp.path().join("j.jsonl"))
                .build()
                .to_driver_runtime_state();
            seed_execution(
                &db,
                &new_chore(&db, &product.id, "o"),
                "completed",
                now - 40 * DAY,
                &oc_state,
            );

            let outcome = run_one_pass(&db, false).await;
            assert_eq!(outcome.errors, 0, "{outcome:?}");
            assert_eq!(outcome.deleted, 2, "{outcome:?}");
            assert!(!codex_old.exists());
            assert!(!oc_old.exists());
        });
    }
}
