//! Runtime persistence, custody, and transcript-discovery adapter layered above
//! [`boss_run_cost_capture`].
//!
//! Keeps `WorkDb`, hub custody checks, delayed Grok recapture tracking, and
//! driver transcript discovery inside `boss_engine_runtime` while delegating
//! transcript parsing and incremental tail accounting to
//! `boss_run_cost_capture`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use serde_json::Value;

pub use boss_run_cost_capture::{
    CaptureError, CapturePersistOutcome, GROK_POST_HOOK_RECAPTURE_DELAY, SubagentSource, TurnSettlement,
};

fn capture_error_from_custody(error: anyhow::Error) -> CaptureError {
    if error.downcast_ref::<crate::hub::projection::CustodyRefused>().is_some() {
        CaptureError::Permanent(error.to_string())
    } else {
        CaptureError::Transient(error.to_string())
    }
}

/// Check a hub transcript against custody before opening it. Local paths have
/// no custody row and retain their ordinary filesystem semantics.
pub fn transcript_read_limit(db: &crate::work::WorkDb, path: &Path) -> Result<Option<u64>, CaptureError> {
    let root = boss_engine_driver::transcript_store::transcript_store_root()
        .map_err(|error| CaptureError::Permanent(error.to_string()))?;
    crate::hub::projection::Custody::new(db.clone(), root)
        .read_limit_at(path)
        .map_err(capture_error_from_custody)
}

struct WorkDbRunCostPersistence<'a> {
    work_db: &'a crate::work::WorkDb,
    #[cfg(any(test, feature = "test-support"))]
    credit_sync_blocked: &'a AtomicBool,
}

impl boss_run_cost_capture::RunCostPersistence for WorkDbRunCostPersistence<'_> {
    fn opencode_usage_capture_enabled(&self, execution_id: &str) -> Result<bool, CaptureError> {
        let is_openrouter = crate::driver_transcript::driver_for_spawned_execution(self.work_db, execution_id)
            .is_some_and(|driver| driver.descriptor().name == boss_protocol::DRIVER_SLUG_OPENROUTER);
        if is_openrouter {
            return Ok(boss_engine_driver::opencode::openrouter::enabled());
        }
        let value = self
            .work_db
            .get_metadata(boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG)
            .map_err(|error| CaptureError::Transient(error.to_string()))?;
        Ok(value.as_deref() != Some("false"))
    }

    fn transcript_read_limit(&self, transcript_path: &Path) -> Result<Option<u64>, CaptureError> {
        transcript_read_limit(self.work_db, transcript_path)
    }

    fn should_capture_provider_usage(&self, execution_id: &str) -> bool {
        self.work_db
            .get_execution(execution_id)
            .ok()
            .is_some_and(|execution| execution.kind == boss_protocol::ExecutionKind::PrReviewGuide)
    }

    fn persist_run_cost_snapshot(
        &self,
        execution_id: &str,
        snapshot: boss_run_cost_capture::RunCostSnapshot,
    ) -> Result<bool, CaptureError> {
        self.work_db
            .set_run_cost_snapshot(execution_id, snapshot)
            .map_err(|error| CaptureError::Transient(error.to_string()))
    }

    fn sync_provider_credits(
        &self,
        execution_id: &str,
        records: &[boss_engine_storage_values::provider_credits::ProviderCreditRecord],
        full_replacement: bool,
    ) -> Result<bool, CaptureError> {
        #[cfg(any(test, feature = "test-support"))]
        if self.credit_sync_blocked.load(Ordering::SeqCst) {
            return Err(CaptureError::Transient("credit sync blocked for test".to_owned()));
        }
        self.work_db
            .sync_provider_credits(execution_id, records, full_replacement)
            .map_err(|error| CaptureError::Transient(error.to_string()))
    }

    fn sync_run_turn_timings(
        &self,
        execution_id: &str,
        records: &[boss_engine_storage_values::turn_timing::RunTurnTimingRecord],
        subagents_incomplete: bool,
        full_replacement: bool,
    ) -> Result<bool, CaptureError> {
        self.work_db
            .sync_run_turn_timings(execution_id, records, subagents_incomplete, full_replacement)
            .map_err(|error| CaptureError::Transient(error.to_string()))
    }

    fn sync_provider_requests(
        &self,
        execution_id: &str,
        records: &[boss_engine_storage_values::provider_requests::ProviderRequestRecord],
    ) -> Result<bool, CaptureError> {
        self.work_db
            .sync_provider_requests(execution_id, records)
            .map_err(|error| CaptureError::Transient(error.to_string()))
    }
}

static PROCESS_CAPTURE: OnceLock<Arc<RunCostCapture>> = OnceLock::new();

/// Process-lifetime capture used by engine sweeps that have no `ServerState`.
/// Production `ServerState` holds the same `Arc` so live-hook capture and
/// teardown/sweep capture serialize on the same per-execution lock. Tests
/// that construct [`RunCostCapture::new`] get an isolated tail map.
pub fn process_run_cost_capture() -> &'static RunCostCapture {
    PROCESS_CAPTURE.get_or_init(|| Arc::new(RunCostCapture::new())).as_ref()
}

/// Shared process-lifetime handle cloned into production `ServerState`.
pub fn shared_run_cost_capture() -> Arc<RunCostCapture> {
    Arc::clone(PROCESS_CAPTURE.get_or_init(|| Arc::new(RunCostCapture::new())))
}

/// Incremental tails keyed by execution id, held on this instance.
#[derive(Default)]
pub struct RunCostCapture {
    core: boss_run_cost_capture::RunCostCaptureCore,
    delayed: StdMutex<HashMap<String, Vec<tokio::task::JoinHandle<()>>>>,
    persist_blocked: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    credit_sync_blocked: AtomicBool,
}

impl RunCostCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Narrow, test-only control handle over this capture instance.
    ///
    /// Production callers must never call this; repository boundary checks
    /// restrict access to `testonly` fixture adapters.
    #[doc(hidden)]
    pub fn __fixture_control(&self) -> RunCostFixtureControl<'_> {
        RunCostFixtureControl { capture: self }
    }

    /// Hold [`Self::capture_and_persist`] in the transient-failure path so a
    /// later drain can replay the same transcript chunk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_persist_blocked_for_test(&self, blocked: bool) {
        self.__fixture_control().set_persist_blocked(blocked);
    }

    /// Hold [`Self::capture_and_persist`] in the transient-failure path *after*
    /// polling the transcript (advancing the tail generation) and right before
    /// `sync_provider_credits` commits, so tests can verify pending credit
    /// replacement survives transient DB failures.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_credit_sync_blocked_for_test(&self, blocked: bool) {
        self.credit_sync_blocked.store(blocked, Ordering::SeqCst);
    }

    pub async fn capture_and_persist(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
    ) -> Result<bool, CaptureError> {
        self.capture_and_persist_from(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            SubagentSource::Local,
        )
        .await
    }

    /// Like [`Self::capture_and_persist`], returning whether usage itself (not
    /// only auxiliary transcript metadata) was observed alongside whether any
    /// row was written.
    pub async fn capture_and_persist_outcome(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
    ) -> Result<CapturePersistOutcome, CaptureError> {
        self.capture_and_persist_outcome_from_inner(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            SubagentSource::Local,
            true,
        )
        .await
    }

    /// Like [`Self::capture_and_persist`], but states where the parent
    /// transcript came from so a hub-custody copy is not mistaken for the
    /// advertised path with a findable subagents directory.
    pub async fn capture_and_persist_from(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
        subagent_source: SubagentSource,
    ) -> Result<bool, CaptureError> {
        self.capture_and_persist_outcome_from_inner(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            subagent_source,
            true,
        )
        .await
        .map(|outcome| outcome.persisted)
    }

    /// Like [`Self::capture_and_persist`], but a no-op when this execution has
    /// no in-memory tail (forgotten after teardown). Delayed Grok recapture
    /// uses this so a finished run cannot resurrect a leaked tail.
    pub async fn recapture_if_present(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
    ) -> Result<bool, CaptureError> {
        self.capture_and_persist_outcome_from_inner(
            work_db,
            execution_id,
            transcript_path,
            containment_root,
            SubagentSource::Local,
            false,
        )
        .await
        .map(|outcome| outcome.persisted)
    }

    async fn capture_and_persist_outcome_from_inner(
        &self,
        work_db: &crate::work::WorkDb,
        execution_id: &str,
        transcript_path: &Path,
        containment_root: Option<&Path>,
        subagent_source: SubagentSource,
        insert_missing: bool,
    ) -> Result<CapturePersistOutcome, CaptureError> {
        if self.persist_blocked.load(Ordering::SeqCst) {
            return Err(CaptureError::Transient("run-cost persist blocked for test".to_owned()));
        }
        let persistence = WorkDbRunCostPersistence {
            work_db,
            #[cfg(any(test, feature = "test-support"))]
            credit_sync_blocked: &self.credit_sync_blocked,
        };
        self.core
            .capture_and_persist_outcome_with(
                &persistence,
                execution_id,
                transcript_path,
                containment_root,
                subagent_source,
                insert_missing,
            )
            .await
    }

    /// Whether this instance still holds an incremental tail for `execution_id`.
    pub fn has_tail(&self, execution_id: &str) -> bool {
        self.core.has_tail(execution_id)
    }

    pub fn forget(&self, execution_id: &str) {
        if let Some(handles) = self
            .delayed
            .lock()
            .expect("run cost capture mutex poisoned")
            .remove(execution_id)
        {
            for handle in handles {
                handle.abort();
            }
        }
        self.core.forget(execution_id);
    }

    /// Track a delayed Grok recapture so [`Self::forget`] can abort it.
    pub fn track_delayed_recapture(&self, execution_id: &str, handle: tokio::task::JoinHandle<()>) {
        let mut delayed = self.delayed.lock().expect("run cost capture mutex poisoned");
        let handles = delayed.entry(execution_id.to_owned()).or_default();
        // Long runs fire this per hook; keep only recaptures still pending.
        handles.retain(|pending| !pending.is_finished());
        handles.push(handle);
    }

    /// Await delayed recapture tasks for one execution (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn drain_delayed_recapture(&self, execution_id: &str) {
        let handles = self
            .delayed
            .lock()
            .expect("run cost capture mutex poisoned")
            .remove(execution_id)
            .unwrap_or_default();
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Settlement state of the parent transcript's latest turn.
    /// Teardown uses this after capture to decide whether to drain a pending
    /// Claude native `turn_duration` row or interrupt a live open turn.
    pub async fn turn_settlement(&self, execution_id: &str) -> TurnSettlement {
        self.core.turn_settlement(execution_id).await
    }
}

/// Narrow, test-only control handle over a [`RunCostCapture`].
///
/// Production callers must never construct or use this handle; repository
/// boundary checks restrict access to `testonly` fixture adapters.
#[doc(hidden)]
pub struct RunCostFixtureControl<'a> {
    capture: &'a RunCostCapture,
}

impl RunCostFixtureControl<'_> {
    /// Hold [`RunCostCapture::capture_and_persist`] in the transient-failure
    /// path so a later drain can replay the same transcript chunk.
    pub fn set_persist_blocked(&self, blocked: bool) {
        self.capture.persist_blocked.store(blocked, Ordering::SeqCst);
    }
}

/// Resolve or discover the primary transcript path and containment root for an
/// execution.
///
/// Prefers `work_runs.transcript_path` when already recorded. When no path was
/// recorded yet (for example a Codex worker that emits no hooks, or a Grok /
/// Antigravity worker that crashed or was stopped before its hook persisted),
/// scans the execution's isolated durable transcript containment root so no
/// completed model call is lost on teardown.
pub fn discover_execution_transcript_path(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let driver = crate::driver_transcript::driver_for_spawned_execution(work_db, execution_id)?;
    let containment_root = driver.transcript_containment_root(execution_id).ok()?;
    if let Some(recorded) = work_db
        .transcript_path_for_execution(execution_id)
        .ok()
        .flatten()
        .filter(|path| !path.trim().is_empty())
    {
        return Some((PathBuf::from(recorded), containment_root));
    }
    let root = containment_root.as_ref()?;
    let state = work_db.get_driver_runtime_state(execution_id).ok().flatten();
    let harness = state
        .as_ref()
        .and_then(boss_engine_driver::DriverRegistry::harness_from_runtime_state)
        .unwrap_or(driver.descriptor().harness);
    let (discovered, persist) = match harness {
        boss_engine_driver::HARNESS_GROK => {
            discover_grok_transcript_in_root(execution_id, root).map(|path| (path, true))?
        }
        boss_engine_driver::HARNESS_AGY => discover_agy_transcript_in_root(work_db, execution_id, root)?,
        boss_engine_driver::HARNESS_CODEX => discover_codex_transcript_in_root(work_db, execution_id, root)?,
        boss_engine_driver::HARNESS_OPENCODE => {
            let journal = root.join("acp-journal.jsonl");
            if !journal.exists() && !root.join("usage.jsonl").exists() {
                return None;
            }
            (journal, true)
        }
        _ => return None,
    };
    if persist {
        let _ = work_db.set_run_transcript_path_if_unset(execution_id, &discovered.to_string_lossy());
    }
    Some((discovered, containment_root))
}

fn discover_grok_transcript_in_root(execution_id: &str, root: &Path) -> Option<PathBuf> {
    if let Some((_, updates_path)) = boss_engine_driver::grok::session_files_for_run(execution_id)
        && (updates_path.exists() || updates_path.with_file_name("usage.json").exists())
    {
        return Some(updates_path);
    }
    let mut candidates = Vec::new();
    collect_files_bounded(root, 4, &mut candidates);
    for candidate in &candidates {
        if candidate.file_name().and_then(|n| n.to_str()) == Some("updates.jsonl") {
            return Some(candidate.clone());
        }
    }
    for candidate in &candidates {
        if candidate.file_name().and_then(|n| n.to_str()) == Some("usage.json") {
            return Some(candidate.with_file_name("updates.jsonl"));
        }
    }
    None
}

fn discover_agy_transcript_in_root(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    root: &Path,
) -> Option<(PathBuf, bool)> {
    if let Some(cid) = work_db
        .get_run_progress_session_identity(execution_id)
        .ok()
        .flatten()
        .filter(|id| !id.trim().is_empty())
    {
        let claimed = root
            .join(cid)
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        if claimed.exists() {
            return Some((claimed, true));
        }
    }
    let entries = std::fs::read_dir(root).ok()?;
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let candidate = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        if let Ok(meta) = std::fs::symlink_metadata(&candidate)
            && meta.is_file()
        {
            let started = agy_first_record_time(&candidate)
                .unwrap_or_else(|| meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH));
            found.push((started, candidate));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    match found.len() {
        0 => None,
        1 => found.into_iter().next().map(|(_, path)| (path, true)),
        // Several conversations: the parent is the one whose first record is
        // earliest. Do not persist the heuristic; the parent keeps appending
        // after subagents finish, so mtime is not identity.
        _ => found.into_iter().next().map(|(_, path)| (path, false)),
    }
}

fn agy_first_record_time(path: &Path) -> Option<std::time::SystemTime> {
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    let value: Value = serde_json::from_str(line).ok()?;
    let stamp = value
        .get("created_at")
        .or_else(|| value.get("timestamp"))
        .and_then(Value::as_str)?;
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|time| std::time::SystemTime::from(time.with_timezone(&chrono::Utc)))
}

fn discover_codex_transcript_in_root(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    root: &Path,
) -> Option<(PathBuf, bool)> {
    let workspace = work_db
        .get_execution(execution_id)
        .ok()?
        .workspace_path
        .filter(|path| !path.trim().is_empty())?;
    let ingress = crate::driver::AgentJsonlFileIngress {
        directory: root.to_owned(),
        filename_prefix: "rollout-".to_owned(),
        filename_suffix: ".jsonl".to_owned(),
        workspace_path: PathBuf::from(workspace),
    };
    let prepared = crate::driver::discovery::PreparedSource::with_baseline(ingress, HashSet::new()).ok()?;
    let scan = crate::driver::discovery::scan_once(&prepared).ok()?;
    match scan.matched.len() {
        1 => scan.matched.into_iter().next().map(|candidate| (candidate.path, true)),
        // Several validated rollouts: live ingress leaves this ambiguous rather
        // than binding the newest mtime. Final capture does the same.
        _ => None,
    }
}

fn collect_files_bounded(dir: &Path, max_depth: usize, out: &mut Vec<PathBuf>) {
    if max_depth == 0 || out.len() >= 256 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if out.len() >= 256 {
            break;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_file() {
            out.push(path);
        } else if ft.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();
    for sub in subdirs {
        collect_files_bounded(&sub, max_depth - 1, out);
    }
}

/// Best-effort final transcript cost capture before an execution's driver state
/// is torn down. Ensures runs that fail, crash, time out, or are orphaned
/// without a live completion hook still persist every model call on disk.
pub async fn capture_final_run_cost_for_execution(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    capture: &RunCostCapture,
) {
    let db = work_db.clone();
    let id = execution_id.to_owned();
    let resolved = match tokio::task::spawn_blocking(move || discover_execution_transcript_path(&db, &id)).await {
        Ok(Some(pair)) => pair,
        Ok(None) | Err(_) => return,
    };
    let (path, containment_root) = resolved;
    let exists = tokio::fs::try_exists(&path).await.unwrap_or(false)
        || (path.file_name().and_then(|n| n.to_str()) == Some("updates.jsonl")
            && tokio::fs::try_exists(path.with_file_name("usage.json"))
                .await
                .unwrap_or(false));
    if !exists {
        return;
    }
    if let Err(error) = capture
        .capture_and_persist(work_db, execution_id, &path, containment_root.as_deref())
        .await
    {
        tracing::warn!(
            execution_id,
            transcript_path = %path.display(),
            %error,
            "best-effort final run cost capture skipped on error",
        );
    }
}

/// Best-effort final transcript cost capture for orphan/reconcile recovery
/// sweeps before driver teardown.
///
/// Gated by the default-ON `reconcile_final_cost_capture` runtime kill switch
/// (mirrored into `work_db` metadata). When off, returns immediately so
/// recovery teardown and release continue unaffected. When on, captures final
/// usage and then calls [`RunCostCapture::forget`] so terminal paths that run
/// after pane release do not re-retain a dead `RunCostTail` entry until engine
/// restart.
pub async fn capture_reconcile_final_run_cost_for_execution(
    work_db: &crate::work::WorkDb,
    execution_id: &str,
    capture: &RunCostCapture,
) {
    match work_db.get_metadata(boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG) {
        Ok(Some(value)) if value == "false" => return,
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                execution_id,
                %error,
                "failed to read reconcile_final_cost_capture flag; proceeding with default-on final capture",
            );
        }
    }
    capture_final_run_cost_for_execution(work_db, execution_id, capture).await;
    capture.forget(execution_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
    use serde_json::json;

    #[test]
    fn halted_and_invalid_custody_refusals_are_permanent() {
        for (state, reason) in [
            (boss_work_db::CustodyState::Halted, "a hole"),
            (boss_work_db::CustodyState::Invalid, "unusable"),
        ] {
            let error = capture_error_from_custody(anyhow::Error::from(crate::hub::projection::CustodyRefused {
                state,
                reason: reason.to_owned(),
            }));
            assert!(
                !error.is_transient(),
                "{state:?} custody must not hold the projector cursor"
            );
            assert!(error.to_string().contains(state.as_str()));
        }
    }

    #[test]
    fn agy_discovery_picks_earliest_first_record_and_does_not_persist_when_ambiguous() {
        let (dir, db) = open_db();
        let product = create_product(&db);
        let task = create_test_chore(&db, &product, "agy parent");
        let execution = create_ready_chore_execution(&db, &task.id);
        let root = dir.path().join("agy-sessions");
        let child = root
            .join("cid-child")
            .join(".system_generated/logs/transcript_full.jsonl");
        let parent = root
            .join("cid-parent")
            .join(".system_generated/logs/transcript_full.jsonl");
        std::fs::create_dir_all(child.parent().unwrap()).unwrap();
        std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
        // Subagent lands first (older mtime) but its first record is later.
        std::fs::write(
            &child,
            r#"{"created_at":"2026-01-01T00:01:00Z","type":"USER_INPUT","step_index":1}"#,
        )
        .unwrap();
        std::fs::write(
            &parent,
            r#"{"created_at":"2026-01-01T00:00:00Z","type":"USER_INPUT","step_index":1}"#,
        )
        .unwrap();
        let (path, persist) = discover_agy_transcript_in_root(&db, &execution.id, &root).unwrap();
        assert_eq!(path, parent);
        assert!(!persist, "ambiguous conversations must not bind a heuristic pick");
    }

    #[test]
    fn legacy_bedrock_discovers_codex_rollout_after_home_reclaim() {
        let (dir, db) = open_db();
        let homes = dir.path().join("homes");
        let store = dir.path().join("executions");
        let _homes = boss_engine_driver::test_support::codex_homes_override(&homes);
        let _store = boss_engine_driver::test_support::transcript_store_override(&store);
        let product = create_product(&db);
        let task = create_test_chore(&db, &product, "legacy bedrock");
        let execution = create_ready_chore_execution(&db, &task.id);
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = std::fs::canonicalize(workspace).unwrap();
        db.start_execution_run(
            &execution.id,
            "worker",
            "repo",
            "lease",
            "ws",
            workspace.to_str().unwrap(),
        )
        .unwrap();
        db.record_execution_launch_config(&execution.id, "bedrock", "test-model", None)
            .unwrap();
        let home = boss_engine_driver::codex::codex_home_for_run(&execution.id).unwrap();
        db.set_driver_runtime_state(
            &execution.id,
            Some(&boss_engine_driver::DriverRuntimeState::new(json!({
                "codex_home": home, "auth_source_path": "", "auth_fingerprint": "", "auth_policy": ""
            }))),
        )
        .unwrap();
        let root = store.join(&execution.id).join("transcripts/codex/sessions");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::os::unix::fs::symlink(&root, home.join("sessions")).unwrap();
        let rollout = root.join("rollout-2026-01-01-legacy.jsonl");
        std::fs::write(
            &rollout,
            format!(
                "{}\n",
                json!({
                    "type": "session_meta", "payload": {"id": "legacy", "cwd": workspace, "originator": "codex_cli_rs"}
                })
            ),
        )
        .unwrap();
        assert!(db.transcript_path_for_execution(&execution.id).unwrap().is_none());
        let driver = crate::driver_transcript::driver_for_spawned_execution(&db, &execution.id).unwrap();
        assert!(matches!(
            driver.pane_conversation(&execution.id),
            Some(boss_engine_driver::PaneConversation::TerminalInterface)
        ));
        std::fs::remove_dir_all(&home).unwrap();
        let (path, containment) = discover_execution_transcript_path(&db, &execution.id).unwrap();
        assert_eq!(path.canonicalize().unwrap(), rollout.canonicalize().unwrap());
        assert_eq!(containment.unwrap(), root.canonicalize().unwrap());
        assert!(matches!(
            driver.pane_conversation(&execution.id),
            Some(boss_engine_driver::PaneConversation::TerminalInterface)
        ));
        // A new OpenCode attempt can reuse the execution while keeping its old rollout.
        let current = store.join(&execution.id).join("transcripts/bedrock/sessions");
        std::fs::create_dir_all(&current).unwrap();
        assert_eq!(
            driver.transcript_containment_root(&execution.id).unwrap(),
            Some(current.canonicalize().unwrap())
        );
        assert!(matches!(
            driver.pane_conversation(&execution.id),
            Some(boss_engine_driver::PaneConversation::ConversationFeed { .. })
        ));
    }

    #[test]
    fn codex_discovery_ignores_newer_unrelated_jsonl_and_refuses_ambiguous_rollouts() {
        let (dir, db) = open_db();
        let product = create_product(&db);
        let task = create_test_chore(&db, &product, "codex discover");
        let execution = create_ready_chore_execution(&db, &task.id);
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = std::fs::canonicalize(&workspace).unwrap();
        db.start_execution_run(
            &execution.id,
            "worker",
            "repo",
            "lease",
            "ws",
            workspace.to_str().unwrap(),
        )
        .unwrap();
        let root = dir.path().join("sessions");
        std::fs::create_dir_all(&root).unwrap();
        let session_meta = |id: &str| {
            format!(
                "{}\n",
                json!({
                    "timestamp": "2026-09-13T21:41:42.000Z",
                    "type": "session_meta",
                    "payload": {
                        "id": id,
                        "cwd": workspace.display().to_string(),
                        "originator": "codex_cli_rs",
                        "cli_version": "0.0.0-test"
                    }
                })
            )
        };
        let valid = root.join("rollout-2026-01-01-sess-a.jsonl");
        std::fs::write(&valid, session_meta("sess-a")).unwrap();
        // Newer name-shaped file that fails session-meta correlation.
        let unrelated = root.join("rollout-zzz-notes.jsonl");
        std::fs::write(&unrelated, "{not-session-meta}\n").unwrap();
        let (path, persist) = discover_codex_transcript_in_root(&db, &execution.id, &root).unwrap();
        assert_eq!(
            std::fs::canonicalize(&path).unwrap(),
            std::fs::canonicalize(&valid).unwrap()
        );
        assert!(persist);

        std::fs::write(root.join("rollout-2026-01-02-sess-b.jsonl"), session_meta("sess-b")).unwrap();
        assert!(
            discover_codex_transcript_in_root(&db, &execution.id, &root).is_none(),
            "several validated rollouts stay unbound"
        );
    }

    #[tokio::test]
    async fn reconcile_final_run_cost_capture_honours_kill_switch_and_evicts_tail() {
        let (dir, db) = open_db();
        let product = create_product(&db);
        let task = create_test_chore(&db, &product, "reconcile final cost capture");
        let execution = create_ready_chore_execution(&db, &task.id);
        db.create_run(
            boss_protocol::CreateRunInput::builder()
                .execution_id(&execution.id)
                .agent_id("worker")
                .status("running")
                .build(),
        )
        .unwrap();

        let transcript_path = dir.path().join("reconcile-transcript.jsonl");
        std::fs::write(
            &transcript_path,
            concat!(
                r#"{"type":"assistant","message":{"id":"msg-1","model":"claude-sonnet-5-5","usage":{"input_tokens":80,"output_tokens":20}}}"#,
                "\n",
            ),
        )
        .unwrap();
        db.set_run_transcript_path(&execution.id, transcript_path.to_str().unwrap())
            .unwrap();

        let capture = RunCostCapture::new();

        // Kill switch OFF: skips capture (run stays unmeasured) and does not
        // insert a tail entry.
        db.set_metadata(boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG, "false")
            .unwrap();
        capture_reconcile_final_run_cost_for_execution(&db, &execution.id, &capture).await;
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, None);
        assert_eq!(records[0].output_tokens, None);
        assert_eq!(records[0].model, None);
        assert!(!capture.has_tail(&execution.id));

        // Kill switch ON (explicit or unset): captures usage and forgets the
        // tail entry so post-release sweeps do not retain it until restart.
        db.set_metadata(boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG, "true")
            .unwrap();
        // Simulate release_pane having already evicted any prior tail entry.
        capture.forget(&execution.id);
        capture_reconcile_final_run_cost_for_execution(&db, &execution.id, &capture).await;

        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, Some(80));
        assert_eq!(records[0].output_tokens, Some(20));
        assert!(
            !capture.has_tail(&execution.id),
            "reconcile final capture must evict the execution's RunCostTail after persisting"
        );
    }
}
