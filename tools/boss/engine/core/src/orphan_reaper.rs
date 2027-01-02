//! Periodic and inferred-death reaper for orphaned worker processes and
//! staged-removal workspace Claude Code scratch trees, gated behind separate
//! three-mode controls (`off`, `log-only`, `enforce`; defaulting to `enforce`).
//!
//! Run-identity lookup, birth-pinned registry parsing, descendant propagation,
//! resident-Bazel sparing, and `SIGTERM`/`SIGKILL` escalation for finished runs
//! are delegated to [`boss_worker_processes`] so detached-process ownership has
//! one implementation. This module owns selection policy and staged
//! `.removing-<id>` workspace/scratch-tree cleanup.
//!
//! ## Safety invariants
//!
//! A candidate process or scratch tree is selected only when every live-owner
//! signal has been ruled out:
//!
//! 1. **Engine startup & re-adoption**: periodic passes do not run while
//!    [`ExecutionCoordinator::startup_recovery_pending`] is set (before
//!    boot-time tmux adoption and reconcile finish). Even after startup, any
//!    execution tracked in [`LiveWorkerStateRegistry`], any non-terminal row
//!    in [`WorkDb`], and any terminal row whose recorded local `shell_pid` or
//!    `tmux_pane_pid` is still alive in the process table (for example an
//!    inferred-`orphaned` worker awaiting [`WorkDb::readopt_inferred_terminal_execution`])
//!    is protected, along with its descendant tree and recorded workspace.
//! 2. **Multi-engine isolation**: an unknown `BOSS_RUN_ID` absent from *this*
//!    engine's [`WorkDb`] is treated as foreign (for example an isolated test
//!    engine on the same machine) and is never signalled.
//! 3. **Positive run ownership in registered workspaces**: inside a registered
//!    workspace (whether leased or free), only processes positively carrying a
//!    finished, dead-shell, leaseless run's `BOSS_RUN_ID` in *this* engine's
//!    [`WorkDb`] are signalled. Unattributed cwd-only matches in registered free
//!    workspaces (for example Cube's `jj status`, a human shell, or an editor)
//!    are reported without signalling, and scratch trees of registered free
//!    workspaces are never deleted on the strength of the free state alone.
//! 4. **Staged `.removing-<id>` directories**: processes whose `cwd` moved into
//!    `.removing-<id>` when Cube renamed a workspace under the repo lock are
//!    always eligible for working-directory selection, even when `<id>` has
//!    already been re-minted for a fresh workspace. The Bazel output base and
//!    Claude scratch tree of `<id>` are swept for `.removing-<id>` only while
//!    `<id>` itself has not been re-minted.
//! 5. **Permanent exemptions**: warm Bazel servers (even when they inherited a
//!    finished worker's `BOSS_RUN_ID`), the engine process and its ancestors
//!    and direct sibling helpers, Boss's own tmux server, and the active
//!    background coordinator generation are never selected.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use boss_execution_contracts::{CubeClient, CubeWorkspaceStatus, LiveWorkerLiveness};
use boss_host_execution::process::workspace_procs::{
    self, LiveProcess, OwnedProcess, Ownership, Signal, SystemWorkspaceProcessTable, WorkspaceProcessTable,
};
use boss_protocol::LiveWorkerState;
use boss_worker_processes::ProcessIdentity;

use crate::config::{ReaperMode, WorkConfig};
use crate::coordinator::ExecutionCoordinator;
use crate::feature_flags::{
    FeatureFlagsStore,
    orphan_process_reaper::{
        ORPHAN_PROCESS_REAPER_ENFORCE_FLAG, ORPHAN_PROCESS_REAPER_FLAG, ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG,
        ORPHAN_SCRATCH_TREE_SWEEP_FLAG,
    },
};
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::work::WorkDb;

/// Structured tracing target written to `engine-trace.jsonl`.
pub const TRACE_TARGET: &str = "boss_engine::orphan_reaper";

/// Default cadence for the background orphan-process and scratch-tree sweep.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(120);

/// Default `SIGTERM` grace period before `SIGKILL` escalation in `enforce` mode.
pub const DEFAULT_TEARDOWN_GRACE: Duration = Duration::from_secs(2);

/// Window for scanning recent terminal executions whose recorded local shell PID
/// might still be alive awaiting re-adoption. Uses the partial index
/// `work_runs_local_shell_ended_idx` so sweep DB reads stay bounded.
const RECENT_TERMINAL_SHELL_WINDOW_SECS: i64 = 7 * 86_400;

/// Bound on parent-chain walks when propagating run attribution.
const MAX_ANCESTRY_DEPTH: usize = 64;

/// Settle wait after `SIGKILL`.
const KILL_SETTLE_WAIT: Duration = Duration::from_secs(2);

static INSTALLED_POLICY: OnceLock<OrphanReaperPolicy> = OnceLock::new();

tokio::task_local! {
    static SCOPED_POLICY: OrphanReaperPolicy;
}

/// Separate mode resolution for orphan-process killing and scratch-tree deletion.
#[derive(Clone, Debug, Default)]
pub struct OrphanReaperPolicy {
    feature_flags: Option<Arc<FeatureFlagsStore>>,
    process_mode_override: Option<ReaperMode>,
    scratch_mode_override: Option<ReaperMode>,
}

impl OrphanReaperPolicy {
    /// Build a live policy from [`WorkConfig`] env overrides and [`FeatureFlagsStore`].
    pub fn from_runtime(config: &WorkConfig, feature_flags: Arc<FeatureFlagsStore>) -> Self {
        Self {
            feature_flags: Some(feature_flags),
            process_mode_override: config.orphan_process_reaper_mode,
            scratch_mode_override: config.orphan_scratch_tree_sweep_mode,
        }
    }

    /// Fixed modes without a backing [`FeatureFlagsStore`], primarily for tests.
    pub fn fixed(process_mode: ReaperMode, scratch_mode: ReaperMode) -> Self {
        Self {
            feature_flags: None,
            process_mode_override: Some(process_mode),
            scratch_mode_override: Some(scratch_mode),
        }
    }

    /// Current mode for orphan-process selection/killing (`Enforce` by default).
    pub fn process_mode(&self) -> ReaperMode {
        if let Some(mode) = self.process_mode_override {
            return mode;
        }
        match self.feature_flags.as_ref() {
            Some(flags) => ReaperMode::from_flags(
                flags.is_enabled(ORPHAN_PROCESS_REAPER_FLAG),
                flags.is_enabled(ORPHAN_PROCESS_REAPER_ENFORCE_FLAG),
            ),
            None => ReaperMode::Enforce,
        }
    }

    /// Current mode for staged-removal Claude scratch-tree deletion (`Enforce` by default).
    pub fn scratch_mode(&self) -> ReaperMode {
        if let Some(mode) = self.scratch_mode_override {
            return mode;
        }
        match self.feature_flags.as_ref() {
            Some(flags) => ReaperMode::from_flags(
                flags.is_enabled(ORPHAN_SCRATCH_TREE_SWEEP_FLAG),
                flags.is_enabled(ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG),
            ),
            None => ReaperMode::Enforce,
        }
    }
}

/// Install the engine-wide [`OrphanReaperPolicy`] once at server startup so
/// inferred-death callers (`reap_leaseless_run_processes`) consult the same
/// live feature flags and config overrides as the periodic sweep.
pub fn install_policy(policy: OrphanReaperPolicy) {
    let _ = INSTALLED_POLICY.set(policy);
}

/// Resolve the active policy: task-local test override first, then installed
/// engine policy, then the default (`Enforce`).
pub fn active_policy() -> OrphanReaperPolicy {
    SCOPED_POLICY
        .try_with(Clone::clone)
        .unwrap_or_else(|_| INSTALLED_POLICY.get().cloned().unwrap_or_default())
}

/// Scope an explicit [`OrphanReaperPolicy`] to `fut` without mutating global
/// state across concurrent tests.
pub async fn with_scoped_policy<F, T>(policy: OrphanReaperPolicy, fut: F) -> T
where
    F: Future<Output = T>,
{
    SCOPED_POLICY.scope(policy, fut).await
}

/// Tunable filesystem and timing roots for a scan pass.
#[derive(Clone, Debug, bon::Builder)]
#[builder(on(String, into))]
pub struct ReaperScanOptions {
    /// Base temp root under which Claude Code creates `claude-<uid>/<slug>/`
    /// (`/tmp` in production; a private temp directory in hermetic tests).
    pub claude_tmp_root: PathBuf,
    /// UID used to derive `claude-<uid>`.
    pub uid: u32,
    /// Optional override for `BOSS_PROCESS_ROOT` passed to `boss-worker-processes`
    /// (`None` uses `boss-worker-processes`'s own default).
    pub process_registry_root: Option<PathBuf>,
    /// Additional Cube workspace pool directories scanned for `.removing-<id>`
    /// directories when no workspace in that pool is currently registered.
    #[builder(default)]
    pub extra_workspace_roots: Vec<PathBuf>,
    /// Grace window between `SIGTERM` and `SIGKILL` for staged `.removing-*`
    /// cwd targets in `enforce` mode.
    #[builder(default = DEFAULT_TEARDOWN_GRACE)]
    pub teardown_grace: Duration,
}

impl Default for ReaperScanOptions {
    fn default() -> Self {
        // SAFETY: `geteuid` has no preconditions.
        let uid = unsafe { libc::geteuid() };
        Self {
            claude_tmp_root: PathBuf::from("/tmp"),
            uid,
            process_registry_root: None,
            extra_workspace_roots: Vec::new(),
            teardown_grace: DEFAULT_TEARDOWN_GRACE,
        }
    }
}

/// One orphaned process selected by a scan pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessCandidate {
    pub process: LiveProcess,
    pub age_secs: u64,
    pub run_id: String,
    pub workspace: String,
    pub reason: String,
}

impl ProcessCandidate {
    pub fn cwd_display(&self) -> String {
        self.process
            .cwd
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_owned())
    }
}

/// One orphaned workspace Claude scratch tree selected by a scan pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchTreeCandidate {
    pub path: PathBuf,
    pub age_secs: u64,
    pub run_id: String,
    pub workspace: String,
    pub reason: String,
}

/// Summary of one orphan-reaper pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OrphanReaperOutcome {
    #[builder(default)]
    pub process_mode: ReaperMode,
    #[builder(default)]
    pub scratch_mode: ReaperMode,
    #[builder(default)]
    pub process_candidates: Vec<ProcessCandidate>,
    /// Unattributed processes observed inside registered free workspaces (or
    /// their Bazel output bases / scratch trees). Reported without signalling.
    #[builder(default)]
    pub observed_unattributed_processes: Vec<ProcessCandidate>,
    #[builder(default)]
    pub scratch_candidates: Vec<ScratchTreeCandidate>,
    #[builder(default)]
    pub killed_pids: Vec<i32>,
    #[builder(default)]
    pub surviving_pids: Vec<i32>,
    #[builder(default)]
    pub deleted_scratch_paths: Vec<PathBuf>,
    #[builder(default)]
    pub skipped_occupied_scratch_paths: Vec<PathBuf>,
}

impl crate::sweep_loop::SweepOutcome for OrphanReaperOutcome {
    fn has_activity(&self) -> bool {
        !self.process_candidates.is_empty()
            || !self.observed_unattributed_processes.is_empty()
            || !self.scratch_candidates.is_empty()
    }

    fn log(&self) {
        tracing::info!(
            target: TRACE_TARGET,
            process_mode = self.process_mode.as_str(),
            scratch_mode = self.scratch_mode.as_str(),
            process_candidates = self.process_candidates.len(),
            observed_unattributed = self.observed_unattributed_processes.len(),
            scratch_candidates = self.scratch_candidates.len(),
            killed = self.killed_pids.len(),
            survived = self.surviving_pids.len(),
            deleted_scratch = self.deleted_scratch_paths.len(),
            skipped_occupied_scratch = self.skipped_occupied_scratch_paths.len(),
            "orphan_reaper: pass complete"
        );
    }
}

/// Spawn the background orphan-process and scratch-tree sweep loop.
pub fn spawn_loop(
    work_db: Arc<WorkDb>,
    cube_client: Arc<dyn CubeClient>,
    live_states: Arc<LiveWorkerStateRegistry>,
    coordinator: Arc<ExecutionCoordinator>,
    policy: OrphanReaperPolicy,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    crate::sweep_loop::spawn_sweep_loop(interval, move || {
        let work_db = Arc::clone(&work_db);
        let cube_client = Arc::clone(&cube_client);
        let live_states = Arc::clone(&live_states);
        let coordinator = Arc::clone(&coordinator);
        let policy = policy.clone();
        async move {
            if coordinator.startup_recovery_pending() {
                tracing::debug!(
                    target: TRACE_TARGET,
                    "orphan_reaper: skipping pass while startup recovery is pending"
                );
                return OrphanReaperOutcome {
                    process_mode: policy.process_mode(),
                    scratch_mode: policy.scratch_mode(),
                    ..OrphanReaperOutcome::default()
                };
            }
            let options = ReaperScanOptions::default();
            run_one_pass(
                work_db.as_ref(),
                cube_client.as_ref(),
                live_states.as_ref(),
                &policy,
                &options,
            )
            .await
        }
    })
}

/// Run one sweep pass against the host process table and Cube workspace listing.
pub async fn run_one_pass(
    work_db: &WorkDb,
    cube_client: &dyn CubeClient,
    live_states: &LiveWorkerStateRegistry,
    policy: &OrphanReaperPolicy,
    options: &ReaperScanOptions,
) -> OrphanReaperOutcome {
    let process_mode = policy.process_mode();
    let scratch_mode = policy.scratch_mode();
    if process_mode == ReaperMode::Off && scratch_mode == ReaperMode::Off {
        return OrphanReaperOutcome {
            process_mode,
            scratch_mode,
            ..OrphanReaperOutcome::default()
        };
    }

    // Fail closed if Cube's workspace inventory cannot be queried: without knowing
    // which workspaces currently hold active leases, working-directory and
    // scratch-tree selection could touch a leased checkout.
    let cube_workspaces = match cube_client.list_workspaces().await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %format!("{err:#}"),
                "orphan_reaper: cube workspace listing failed; skipping pass fail-closed"
            );
            return OrphanReaperOutcome {
                process_mode,
                scratch_mode,
                ..OrphanReaperOutcome::default()
            };
        }
    };

    let work_db = work_db.clone();
    let live_snapshot = live_states.snapshot();
    let policy = policy.clone();
    let options = options.clone();
    match tokio::task::spawn_blocking(move || {
        let table = SystemWorkspaceProcessTable;
        scan_and_act_with_snapshot(&work_db, &cube_workspaces, &live_snapshot, &table, &policy, &options)
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %err,
                "orphan_reaper: blocking scan task failed"
            );
            OrphanReaperOutcome {
                process_mode,
                scratch_mode,
                ..OrphanReaperOutcome::default()
            }
        }
    }
}

/// Synchronous entry point accepting an explicit [`WorkspaceProcessTable`],
/// used by deterministic unit tests as well as the blocking worker above.
pub fn scan_and_act(
    work_db: &WorkDb,
    cube_workspaces: &[CubeWorkspaceStatus],
    live_states: &LiveWorkerStateRegistry,
    table: &dyn WorkspaceProcessTable,
    policy: &OrphanReaperPolicy,
    options: &ReaperScanOptions,
) -> OrphanReaperOutcome {
    let live_snapshot = live_states.snapshot();
    scan_and_act_with_snapshot(work_db, cube_workspaces, &live_snapshot, table, policy, options)
}

/// Reap (or log in `log-only` mode) escaped processes carrying `execution_id`'s
/// `BOSS_RUN_ID` when that execution has provably finished locally with no
/// workspace lease.
///
/// Reloads the row from [`WorkDb`] and verifies that the execution is terminal,
/// local, holds no Cube lease, is not tracked in `live_states`, and has no live
/// recorded `shell_pid` or `tmux_pane_pid` before delegating cleanup or
/// report-only inspection to [`boss_worker_processes`].
pub async fn reap_finished_leaseless_run(
    work_db: &WorkDb,
    execution_id: &str,
    live_states: Option<&dyn LiveWorkerLiveness>,
    mode: ReaperMode,
) -> Result<OrphanReaperOutcome> {
    let mut outcome = OrphanReaperOutcome {
        process_mode: mode,
        scratch_mode: ReaperMode::Off,
        ..OrphanReaperOutcome::default()
    };
    if mode == ReaperMode::Off {
        return Ok(outcome);
    }
    if live_states.is_some_and(|live| live.is_run_live(execution_id)) {
        return Ok(outcome);
    }

    let execution = match work_db.get_execution(execution_id) {
        Ok(exec) => exec,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                execution_id,
                error = %format!("{err:#}"),
                "orphan_reaper: execution lookup failed for leaseless run; skipping fail-closed"
            );
            return Ok(outcome);
        }
    };
    if !execution.status.is_terminal() || execution.cube_lease_id.is_some() {
        return Ok(outcome);
    }
    if !execution_is_local(work_db, execution_id) {
        return Ok(outcome);
    }

    // Fail closed if any recorded shell/pane PID lookup fails or reports the
    // shell alive.
    for (kind, lookup) in [
        ("shell_pid", work_db.latest_local_shell_pid_for_execution(execution_id)),
        (
            "tmux_pane_pid",
            work_db.latest_local_tmux_pane_pid_for_execution(execution_id),
        ),
    ] {
        let recorded = match lookup {
            Ok(pid) => pid,
            Err(err) => {
                tracing::warn!(
                    target: TRACE_TARGET,
                    execution_id,
                    kind,
                    error = %format!("{err:#}"),
                    "orphan_reaper: recorded worker pid lookup failed for leaseless run; treating as alive (fail-closed)"
                );
                return Ok(outcome);
            }
        };
        if let Some(pid) = recorded.and_then(|p| u32::try_from(p).ok()).filter(|p| *p > 1) {
            match boss_worker_processes::shell_alive("BOSS_RUN_ID", execution_id, pid).await {
                Ok(true) => return Ok(outcome),
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        target: TRACE_TARGET,
                        execution_id,
                        pid,
                        error = %format!("{err:#}"),
                        "orphan_reaper: shell_alive probe failed for leaseless run; treating as alive (fail-closed)"
                    );
                    return Ok(outcome);
                }
            }
        }
    }

    let workspace_label = resolve_execution_workspace_label(&execution, &[], None);
    let reason = format!("BOSS_RUN_ID={execution_id} belongs to finished leaseless run");
    let table = SystemWorkspaceProcessTable;
    let now_micros = table.now_micros();

    match mode {
        ReaperMode::Off => {}
        ReaperMode::LogOnly => {
            let cleanup = boss_worker_processes::cleanup_report_only("BOSS_RUN_ID", execution_id, "").await?;
            record_worker_process_report_only(
                &cleanup,
                execution_id,
                &workspace_label,
                &reason,
                |pid| table.snapshot(pid).ok(),
                now_micros,
                &mut outcome,
            );
        }
        ReaperMode::Enforce => {
            // Capture pre-signal metadata for structured audit logs before cleanup stops them.
            let pre_meta: HashMap<i32, LiveProcess> = table
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|p| (p.pid, p))
                .collect();
            let cleanup = boss_worker_processes::cleanup_allow_remaining("BOSS_RUN_ID", execution_id, "").await?;
            record_worker_process_enforce(
                &cleanup,
                execution_id,
                &workspace_label,
                &reason,
                |pid| pre_meta.get(&pid).cloned(),
                now_micros,
                &mut outcome,
            );
        }
    }

    Ok(outcome)
}

#[derive(Clone, Debug)]
enum RunClassification {
    Protected,
    ReapableFinished { workspace: String },
}

#[derive(Clone, Debug)]
struct CwdTarget {
    dir: PathBuf,
    workspace: String,
    run_id: String,
    reason: String,
    /// True only for staged `.removing-<id>` directories (and their non-reused
    /// output bases / scratch trees). False for registered free workspaces,
    /// where unattributed cwd-only matches are reported without signalling.
    signal_eligible: bool,
}

fn scan_and_act_with_snapshot(
    work_db: &WorkDb,
    cube_workspaces: &[CubeWorkspaceStatus],
    live_snapshot: &[LiveWorkerState],
    table: &dyn WorkspaceProcessTable,
    policy: &OrphanReaperPolicy,
    options: &ReaperScanOptions,
) -> OrphanReaperOutcome {
    let process_mode = policy.process_mode();
    let scratch_mode = policy.scratch_mode();
    let mut outcome = OrphanReaperOutcome {
        process_mode,
        scratch_mode,
        ..OrphanReaperOutcome::default()
    };
    if process_mode == ReaperMode::Off && scratch_mode == ReaperMode::Off {
        return outcome;
    }

    let processes = match table.list() {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %err,
                "orphan_reaper: process table enumeration failed; skipping pass fail-closed"
            );
            return outcome;
        }
    };
    let by_pid: HashMap<i32, &LiveProcess> = processes.iter().map(|p| (p.pid, p)).collect();
    let now_micros = table.now_micros();
    let now_epoch_secs = boss_engine_utils::epoch_time::now_epoch_secs();

    let direct_identities = match boss_worker_processes::list_identities_sync(options.process_registry_root.as_deref())
    {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %format!("{err:#}"),
                "orphan_reaper: worker process identity listing failed; skipping pass fail-closed"
            );
            return outcome;
        }
    };

    // 1. Gather every protected run, protected lease, protected workspace, and
    //    seeded live shell/pane root PID so macOS platform-binary descendants
    //    of live or awaiting-readoption runs are protected even when
    //    KERN_PROCARGS2 hides their environment.
    let mut run_classifications: HashMap<String, RunClassification> = HashMap::new();
    let mut protected_workspace_ids: HashSet<String> = HashSet::new();
    let mut protected_workspace_paths: HashSet<PathBuf> = HashSet::new();
    let mut seeded_live_pid_runs: HashMap<i32, String> = HashMap::new();
    let mut active_cube_leases: HashSet<String> = HashSet::new();

    for ws in cube_workspaces {
        if let Some(lease_id) = ws.lease_id.as_ref().filter(|s| !s.is_empty()) {
            active_cube_leases.insert(lease_id.clone());
        }
        // Only `"free"` workspaces with `lease_id == None` are unleased. Any
        // `"leased"` (or transitional non-free) state is protected from
        // working-directory observation and `.removing-*` checks.
        if ws.state != "free" || ws.lease_id.is_some() {
            protected_workspace_ids.insert(ws.workspace_id.clone());
            record_protected_path(&mut protected_workspace_paths, &ws.workspace_path);
        }
    }

    for state in live_snapshot {
        if !state.activity.is_terminal() {
            run_classifications.insert(state.run_id.clone(), RunClassification::Protected);
            seed_live_pid(
                &mut seeded_live_pid_runs,
                state.shell_pid,
                &state.run_id,
                &by_pid,
                &direct_identities,
            );
        }
    }

    // Fail closed if any WorkDb liveness query errors.
    let non_terminal_ws = match work_db.list_non_terminal_executions_with_workspace() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(target: TRACE_TARGET, error = %format!("{err:#}"), "orphan_reaper: non-terminal workspace query failed");
            return outcome;
        }
    };
    for exec in &non_terminal_ws {
        run_classifications.insert(exec.id.clone(), RunClassification::Protected);
        protect_execution_workspace(exec, &mut protected_workspace_ids, &mut protected_workspace_paths);
        if let Err(err) = seed_recorded_worker_pids(
            work_db,
            &exec.id,
            &mut seeded_live_pid_runs,
            &by_pid,
            &direct_identities,
        ) {
            tracing::warn!(
                target: TRACE_TARGET,
                execution_id = %exec.id,
                error = %format!("{err:#}"),
                "orphan_reaper: recorded pid lookup failed for non-terminal execution; skipping pass fail-closed"
            );
            return outcome;
        }
    }

    let in_flight = match work_db.list_in_flight_executions() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(target: TRACE_TARGET, error = %format!("{err:#}"), "orphan_reaper: in-flight execution query failed");
            return outcome;
        }
    };
    for exec in &in_flight {
        run_classifications.insert(exec.id.clone(), RunClassification::Protected);
        protect_execution_workspace(exec, &mut protected_workspace_ids, &mut protected_workspace_paths);
        if let Err(err) = seed_recorded_worker_pids(
            work_db,
            &exec.id,
            &mut seeded_live_pid_runs,
            &by_pid,
            &direct_identities,
        ) {
            tracing::warn!(
                target: TRACE_TARGET,
                execution_id = %exec.id,
                error = %format!("{err:#}"),
                "orphan_reaper: recorded pid lookup failed for in-flight execution; skipping pass fail-closed"
            );
            return outcome;
        }
    }

    let holding_lease = match work_db.list_terminal_executions_holding_lease() {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %format!("{err:#}"),
                "orphan_reaper: terminal lease-holder query failed; skipping pass fail-closed"
            );
            return outcome;
        }
    };
    for exec in &holding_lease {
        let lease_still_active = exec
            .cube_lease_id
            .as_deref()
            .is_some_and(|lease| active_cube_leases.contains(lease));
        let worker_still_alive = recorded_worker_pid_still_alive(work_db, &exec.id, &by_pid, &direct_identities);
        if lease_still_active || worker_still_alive {
            run_classifications.insert(exec.id.clone(), RunClassification::Protected);
            protect_execution_workspace(exec, &mut protected_workspace_ids, &mut protected_workspace_paths);
            if worker_still_alive
                && let Err(err) = seed_recorded_worker_pids(
                    work_db,
                    &exec.id,
                    &mut seeded_live_pid_runs,
                    &by_pid,
                    &direct_identities,
                )
            {
                tracing::warn!(
                    target: TRACE_TARGET,
                    execution_id = %exec.id,
                    error = %format!("{err:#}"),
                    "orphan_reaper: recorded pid lookup failed for lease-holding execution; skipping pass fail-closed"
                );
                return outcome;
            }
        }
    }

    let recent_terminal = match work_db
        .list_recent_terminal_execution_refs_with_local_shell_pid(RECENT_TERMINAL_SHELL_WINDOW_SECS, now_epoch_secs)
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %format!("{err:#}"),
                "orphan_reaper: recent terminal shell-pid query failed; skipping pass fail-closed"
            );
            return outcome;
        }
    };
    for row in recent_terminal {
        if recorded_worker_pid_still_alive(work_db, &row.id, &by_pid, &direct_identities) {
            run_classifications.insert(row.id.clone(), RunClassification::Protected);
            if let Err(err) =
                seed_recorded_worker_pids(work_db, &row.id, &mut seeded_live_pid_runs, &by_pid, &direct_identities)
            {
                tracing::warn!(
                    target: TRACE_TARGET,
                    execution_id = %row.id,
                    error = %format!("{err:#}"),
                    "orphan_reaper: recorded pid lookup failed for recent terminal execution; skipping pass fail-closed"
                );
                return outcome;
            }
            match work_db.get_execution(&row.id) {
                Ok(exec) => {
                    protect_execution_workspace(&exec, &mut protected_workspace_ids, &mut protected_workspace_paths);
                }
                Err(err) => {
                    tracing::warn!(
                        target: TRACE_TARGET,
                        execution_id = %row.id,
                        error = %format!("{err:#}"),
                        "orphan_reaper: execution lookup failed for live terminal shell; skipping pass fail-closed"
                    );
                    return outcome;
                }
            }
        }
    }

    let active_bg_token = match active_bg_coordinator_token(work_db) {
        Ok(token) => token,
        Err(err) => {
            tracing::warn!(
                target: TRACE_TARGET,
                error = %format!("{err:#}"),
                "orphan_reaper: bg coordinator lookup failed; skipping pass fail-closed"
            );
            return outcome;
        }
    };

    // Classify every distinct BOSS_RUN_ID actually present in the live process table.
    let mut distinct_run_ids: HashSet<String> = direct_identities.values().filter_map(|id| id.run_id.clone()).collect();
    distinct_run_ids.extend(seeded_live_pid_runs.values().cloned());

    for run_id in distinct_run_ids {
        if run_classifications.contains_key(&run_id) {
            continue;
        }
        let classification = classify_run_id(
            work_db,
            &run_id,
            cube_workspaces,
            &active_cube_leases,
            &by_pid,
            &direct_identities,
        );
        run_classifications.insert(run_id, classification);
    }

    // If any live/protected process has its cwd inside a free workspace (for
    // example an untracked helper or awaiting-readoption worker), protect that
    // workspace for this pass as well.
    let caller_protected: HashSet<i32> = ancestry_pids(table.own_pid(), &by_pid).into_iter().collect();
    let helper_parent = by_pid.get(&table.own_pid()).map(|p| p.ppid).filter(|pid| *pid > 1);

    for proc in &processes {
        let effective_run = effective_run_id_for_process(proc, &by_pid, &direct_identities, &seeded_live_pid_runs);
        if let Some(run_id) = effective_run
            && matches!(run_classifications.get(&run_id), Some(RunClassification::Protected))
            && let Some(cwd) = proc.cwd.as_deref()
        {
            for ws in cube_workspaces {
                if path_is_inside_either_spelling(cwd, &ws.workspace_path)
                    || workspace_procs::claude_scratchpad_roots_in(
                        &options.claude_tmp_root,
                        options.uid,
                        &ws.workspace_path,
                    )
                    .iter()
                    .any(|scratch| cwd.starts_with(scratch))
                {
                    protected_workspace_ids.insert(ws.workspace_id.clone());
                    record_protected_path(&mut protected_workspace_paths, &ws.workspace_path);
                }
            }
        }
    }

    // 2. Build working-directory targets and scratch-tree deletion candidates:
    //    - `.removing-<id>` dirs produce signal-eligible cwd targets and
    //      (when not re-minted) scratch-tree deletion candidates.
    //    - Registered free workspaces produce report-only cwd targets only
    //      (never signalled without positive run ownership, and never scratch-deleted).
    let bazel_servers: Vec<&LiveProcess> = processes
        .iter()
        .filter(|p| workspace_procs::bazel::is_bazel_server(p))
        .collect();

    let (cwd_targets, scratch_candidates) = build_workspace_and_scratch_targets(
        cube_workspaces,
        &protected_workspace_ids,
        &protected_workspace_paths,
        &bazel_servers,
        options,
    );

    // 3. Process selection & enforcement.
    if process_mode != ReaperMode::Off {
        // Track finished runs whose processes are eligible for `boss-worker-processes`
        // cleanup, while ensuring we never pass a run id that also appears on an
        // unconditionally protected ancestor/coordinator process.
        let mut protected_run_ids: HashSet<String> = HashSet::new();
        for proc in &processes {
            let is_caller_or_bg = proc.pid <= 1
                || caller_protected.contains(&proc.pid)
                || is_active_bg_coordinator_process(proc, &by_pid, &direct_identities, active_bg_token.as_deref());
            if is_caller_or_bg
                && let Some(run_id) =
                    effective_run_id_for_process(proc, &by_pid, &direct_identities, &seeded_live_pid_runs)
            {
                protected_run_ids.insert(run_id);
            }
        }

        let mut reapable_runs: BTreeMap<String, String> = BTreeMap::new();
        let mut cwd_kill_candidates: Vec<ProcessCandidate> = Vec::new();
        let mut observed_unattributed: Vec<ProcessCandidate> = Vec::new();

        for proc in &processes {
            if is_unconditionally_protected(
                proc,
                &by_pid,
                &caller_protected,
                helper_parent,
                &direct_identities,
                active_bg_token.as_deref(),
            ) {
                continue;
            }

            let effective_run = effective_run_id_for_process(proc, &by_pid, &direct_identities, &seeded_live_pid_runs);

            if let Some(run_id) = effective_run {
                if !protected_run_ids.contains(&run_id)
                    && let Some(RunClassification::ReapableFinished { workspace }) = run_classifications.get(&run_id)
                {
                    let resolved_ws = if workspace != "none" {
                        workspace.clone()
                    } else {
                        workspace_from_process_cwd(proc.cwd.as_deref(), cube_workspaces)
                            .unwrap_or_else(|| "none".to_owned())
                    };
                    reapable_runs.entry(run_id).or_insert(resolved_ws);
                }
                // Protected or unknown/foreign BOSS_RUN_ID: never fall through to cwd!
                continue;
            }

            // Unattributed process: `.removing-<id>` targets are signal-eligible;
            // registered free-workspace targets are report-only.
            if let Some(cwd) = proc.cwd.as_deref()
                && let Some(target) = cwd_targets.iter().find(|t| cwd.starts_with(&t.dir))
            {
                let age_secs = now_micros.saturating_sub(proc.start_micros) / 1_000_000;
                let cand = ProcessCandidate {
                    process: proc.clone(),
                    age_secs,
                    run_id: target.run_id.clone(),
                    workspace: target.workspace.clone(),
                    reason: target.reason.clone(),
                };
                if target.signal_eligible {
                    cwd_kill_candidates.push(cand);
                } else {
                    observed_unattributed.push(cand);
                }
            }
        }

        // 3a. Run-identity-owned finished runs: delegate inspection and TERM/KILL
        //     escalation to `boss-worker-processes` so env, birth-pinned registry,
        //     descendant propagation, resident-Bazel sparing, and identity fencing
        //     have one implementation.
        for (run_id, workspace_label) in reapable_runs {
            let reason = format!("BOSS_RUN_ID={run_id} belongs to finished run with no active lease");
            match process_mode {
                ReaperMode::Off => {}
                ReaperMode::LogOnly => {
                    match boss_worker_processes::cleanup_report_only_sync(
                        "BOSS_RUN_ID",
                        &run_id,
                        "",
                        options.process_registry_root.as_deref(),
                    ) {
                        Ok(cleanup) => {
                            record_worker_process_report_only(
                                &cleanup,
                                &run_id,
                                &workspace_label,
                                &reason,
                                |pid| by_pid.get(&pid).copied().cloned(),
                                now_micros,
                                &mut outcome,
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: TRACE_TARGET,
                                run = %run_id,
                                error = %format!("{err:#}"),
                                "orphan_reaper: worker-processes report-only scan failed"
                            );
                        }
                    }
                }
                ReaperMode::Enforce => {
                    match boss_worker_processes::cleanup_allow_remaining_sync(
                        "BOSS_RUN_ID",
                        &run_id,
                        "",
                        options.process_registry_root.as_deref(),
                    ) {
                        Ok(cleanup) => {
                            record_worker_process_enforce(
                                &cleanup,
                                &run_id,
                                &workspace_label,
                                &reason,
                                |pid| by_pid.get(&pid).copied().cloned(),
                                now_micros,
                                &mut outcome,
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                target: TRACE_TARGET,
                                run = %run_id,
                                error = %format!("{err:#}"),
                                "orphan_reaper: worker-processes cleanup failed"
                            );
                        }
                    }
                }
            }
        }

        // 3b. Staged `.removing-<id>` cwd-only candidates.
        cwd_kill_candidates.sort_by_key(|c| c.process.pid);
        act_on_process_candidates(
            table,
            process_mode,
            options.teardown_grace,
            cwd_kill_candidates,
            &mut outcome,
        );

        // 3c. Report unattributed processes in registered free workspaces without signalling.
        observed_unattributed.sort_by_key(|c| c.process.pid);
        report_unattributed_free_workspace_processes(process_mode, observed_unattributed, &mut outcome);

        outcome.process_candidates.sort_by_key(|c| c.process.pid);
        outcome.killed_pids.sort_unstable();
        outcome.killed_pids.dedup();
        outcome.surviving_pids.sort_unstable();
        outcome.surviving_pids.dedup();
    }

    // 4. Scratch-tree logging & deletion (separate control from process killing).
    if scratch_mode != ReaperMode::Off {
        act_on_scratch_candidates(table, scratch_mode, options, scratch_candidates, &mut outcome);
    }

    outcome
}

fn placeholder_process(pid: i32) -> LiveProcess {
    LiveProcess {
        pid,
        ppid: 0,
        start_micros: 0,
        command: "<unknown>".to_owned(),
        argv: Vec::new(),
        cwd: None,
    }
}

fn record_worker_process_report_only(
    cleanup: &boss_worker_processes::Cleanup,
    run_id: &str,
    workspace: &str,
    reason: &str,
    lookup: impl Fn(i32) -> Option<LiveProcess>,
    now_micros: u64,
    outcome: &mut OrphanReaperOutcome,
) {
    for &raw_pid in &cleanup.remaining {
        let Ok(pid) = i32::try_from(raw_pid) else {
            continue;
        };
        let proc = lookup(pid).unwrap_or_else(|| placeholder_process(pid));
        let age_secs = if proc.start_micros > 0 {
            now_micros.saturating_sub(proc.start_micros) / 1_000_000
        } else {
            0
        };
        let cand = ProcessCandidate {
            process: proc,
            age_secs,
            run_id: run_id.to_owned(),
            workspace: workspace.to_owned(),
            reason: reason.to_owned(),
        };
        tracing::info!(
            target: TRACE_TARGET,
            kind = "process",
            mode = ReaperMode::LogOnly.as_str(),
            action = "would_kill",
            pid = cand.process.pid,
            command = %cand.process.command,
            argv = %cand.process.argv_summary(),
            age_secs = cand.age_secs,
            cwd = %cand.cwd_display(),
            run = %cand.run_id,
            workspace = %cand.workspace,
            reason = %cand.reason,
            "orphan_reaper: would kill orphaned process"
        );
        outcome.process_candidates.push(cand);
    }
}

fn record_worker_process_enforce(
    cleanup: &boss_worker_processes::Cleanup,
    run_id: &str,
    workspace: &str,
    reason: &str,
    lookup: impl Fn(i32) -> Option<LiveProcess>,
    now_micros: u64,
    outcome: &mut OrphanReaperOutcome,
) {
    let surviving: HashSet<u32> = cleanup.remaining.iter().chain(&cleanup.unknown).copied().collect();
    let sigkilled: HashSet<u32> = cleanup.killed.iter().copied().collect();
    let mut all_pids: BTreeSet<u32> = BTreeSet::new();
    all_pids.extend(cleanup.terminated.iter().copied());
    all_pids.extend(cleanup.killed.iter().copied());
    all_pids.extend(cleanup.remaining.iter().copied());

    for raw_pid in all_pids {
        let Ok(pid) = i32::try_from(raw_pid) else {
            continue;
        };
        let proc = lookup(pid).unwrap_or_else(|| placeholder_process(pid));
        let age_secs = if proc.start_micros > 0 {
            now_micros.saturating_sub(proc.start_micros) / 1_000_000
        } else {
            0
        };
        let cand = ProcessCandidate {
            process: proc,
            age_secs,
            run_id: run_id.to_owned(),
            workspace: workspace.to_owned(),
            reason: reason.to_owned(),
        };
        if surviving.contains(&raw_pid) {
            outcome.surviving_pids.push(pid);
            tracing::warn!(
                target: TRACE_TARGET,
                kind = "process",
                mode = ReaperMode::Enforce.as_str(),
                action = "survived",
                pid = cand.process.pid,
                command = %cand.process.command,
                argv = %cand.process.argv_summary(),
                age_secs = cand.age_secs,
                cwd = %cand.cwd_display(),
                run = %cand.run_id,
                workspace = %cand.workspace,
                reason = %cand.reason,
                "orphan_reaper: orphaned process survived SIGTERM and SIGKILL"
            );
        } else {
            outcome.killed_pids.push(pid);
            let signal = if sigkilled.contains(&raw_pid) {
                "SIGKILL"
            } else {
                "SIGTERM"
            };
            tracing::info!(
                target: TRACE_TARGET,
                kind = "process",
                mode = ReaperMode::Enforce.as_str(),
                action = "killed",
                signal = signal,
                pid = cand.process.pid,
                command = %cand.process.command,
                argv = %cand.process.argv_summary(),
                age_secs = cand.age_secs,
                cwd = %cand.cwd_display(),
                run = %cand.run_id,
                workspace = %cand.workspace,
                reason = %cand.reason,
                "orphan_reaper: killed orphaned process"
            );
        }
        outcome.process_candidates.push(cand);
    }
}

fn report_unattributed_free_workspace_processes(
    mode: ReaperMode,
    observed: Vec<ProcessCandidate>,
    outcome: &mut OrphanReaperOutcome,
) {
    for cand in &observed {
        tracing::info!(
            target: TRACE_TARGET,
            kind = "process",
            mode = mode.as_str(),
            action = "observed_unattributed",
            pid = cand.process.pid,
            command = %cand.process.command,
            argv = %cand.process.argv_summary(),
            age_secs = cand.age_secs,
            cwd = %cand.cwd_display(),
            run = %cand.run_id,
            workspace = %cand.workspace,
            reason = %cand.reason,
            "orphan_reaper: observed unattributed process in free workspace (not signalling without run ownership)"
        );
    }
    outcome.observed_unattributed_processes.extend(observed);
}

enum ProcessVerification {
    Gone,
    StillAlive,
    Uninspectable(std::io::Error),
}

fn verify_process_exit(table: &dyn WorkspaceProcessTable, cand: &ProcessCandidate) -> ProcessVerification {
    match table.snapshot(cand.process.pid) {
        Ok(live) if live.start_micros == cand.process.start_micros => ProcessVerification::StillAlive,
        Ok(_) => ProcessVerification::Gone,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) => {
            ProcessVerification::Gone
        }
        Err(err) => ProcessVerification::Uninspectable(err),
    }
}

fn act_on_process_candidates(
    table: &dyn WorkspaceProcessTable,
    mode: ReaperMode,
    teardown_grace: Duration,
    candidates: Vec<ProcessCandidate>,
    outcome: &mut OrphanReaperOutcome,
) {
    if candidates.is_empty() {
        return;
    }
    match mode {
        ReaperMode::Off => {}
        ReaperMode::LogOnly => {
            for cand in &candidates {
                tracing::info!(
                    target: TRACE_TARGET,
                    kind = "process",
                    mode = mode.as_str(),
                    action = "would_kill",
                    pid = cand.process.pid,
                    command = %cand.process.command,
                    argv = %cand.process.argv_summary(),
                    age_secs = cand.age_secs,
                    cwd = %cand.cwd_display(),
                    run = %cand.run_id,
                    workspace = %cand.workspace,
                    reason = %cand.reason,
                    "orphan_reaper: would kill orphaned process"
                );
            }
            outcome.process_candidates.extend(candidates);
        }
        ReaperMode::Enforce => {
            let owned: Vec<OwnedProcess> = candidates
                .iter()
                .map(|c| OwnedProcess {
                    process: c.process.clone(),
                    ownership: Ownership::Descendant { root: c.process.pid },
                })
                .collect();

            let mut last_signal_by_pid: HashMap<i32, &'static str> = HashMap::new();
            for sent in workspace_procs::signal_owned(table, &owned, Signal::Term) {
                last_signal_by_pid.insert(sent.pid, sent.signal.as_str());
            }
            workspace_procs::wait_for_exit(table, &owned, teardown_grace);

            match workspace_procs::escalation_scan(table, &owned) {
                Ok(second) if !second.owned.is_empty() => {
                    for sent in workspace_procs::signal_owned(table, &second.owned, Signal::Kill) {
                        last_signal_by_pid.insert(sent.pid, sent.signal.as_str());
                    }
                    workspace_procs::wait_for_exit(table, &second.owned, KILL_SETTLE_WAIT);
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        target: TRACE_TARGET,
                        error = %err,
                        "orphan_reaper: escalation scan failed; could not send SIGKILL to surviving candidates"
                    );
                }
            }

            for cand in &candidates {
                match verify_process_exit(table, cand) {
                    ProcessVerification::StillAlive => {
                        outcome.surviving_pids.push(cand.process.pid);
                        tracing::warn!(
                            target: TRACE_TARGET,
                            kind = "process",
                            mode = mode.as_str(),
                            action = "survived",
                            pid = cand.process.pid,
                            command = %cand.process.command,
                            argv = %cand.process.argv_summary(),
                            age_secs = cand.age_secs,
                            cwd = %cand.cwd_display(),
                            run = %cand.run_id,
                            workspace = %cand.workspace,
                            reason = %cand.reason,
                            "orphan_reaper: orphaned process survived SIGTERM and SIGKILL"
                        );
                    }
                    ProcessVerification::Uninspectable(err) => {
                        outcome.surviving_pids.push(cand.process.pid);
                        tracing::warn!(
                            target: TRACE_TARGET,
                            kind = "process",
                            mode = mode.as_str(),
                            action = "survived",
                            error = %err,
                            pid = cand.process.pid,
                            command = %cand.process.command,
                            argv = %cand.process.argv_summary(),
                            age_secs = cand.age_secs,
                            cwd = %cand.cwd_display(),
                            run = %cand.run_id,
                            workspace = %cand.workspace,
                            reason = %cand.reason,
                            "orphan_reaper: could not verify process exit after SIGTERM and SIGKILL"
                        );
                    }
                    ProcessVerification::Gone => {
                        if last_signal_by_pid.contains_key(&cand.process.pid) {
                            outcome.killed_pids.push(cand.process.pid);
                        }
                        let signal = last_signal_by_pid
                            .get(&cand.process.pid)
                            .copied()
                            .unwrap_or("exited_before_signal");
                        tracing::info!(
                            target: TRACE_TARGET,
                            kind = "process",
                            mode = mode.as_str(),
                            action = "killed",
                            signal = signal,
                            pid = cand.process.pid,
                            command = %cand.process.command,
                            argv = %cand.process.argv_summary(),
                            age_secs = cand.age_secs,
                            cwd = %cand.cwd_display(),
                            run = %cand.run_id,
                            workspace = %cand.workspace,
                            reason = %cand.reason,
                            "orphan_reaper: killed orphaned process"
                        );
                    }
                }
            }
            outcome.process_candidates.extend(candidates);
        }
    }
}

fn act_on_scratch_candidates(
    table: &dyn WorkspaceProcessTable,
    mode: ReaperMode,
    options: &ReaperScanOptions,
    candidates: Vec<ScratchTreeCandidate>,
    outcome: &mut OrphanReaperOutcome,
) {
    if candidates.is_empty() {
        return;
    }
    match mode {
        ReaperMode::Off => {}
        ReaperMode::LogOnly => {
            for cand in &candidates {
                tracing::info!(
                    target: TRACE_TARGET,
                    kind = "scratch_tree",
                    mode = mode.as_str(),
                    action = "would_delete",
                    path = %cand.path.display(),
                    age_secs = cand.age_secs,
                    run = %cand.run_id,
                    workspace = %cand.workspace,
                    reason = %cand.reason,
                    "orphan_reaper: would delete orphaned workspace scratch tree"
                );
            }
            outcome.scratch_candidates = candidates;
        }
        ReaperMode::Enforce => {
            let post_processes = match table.list() {
                Ok(list) => list,
                Err(err) => {
                    tracing::warn!(
                        target: TRACE_TARGET,
                        error = %err,
                        "orphan_reaper: post-reap process enumeration failed; skipping scratch-tree deletion fail-closed"
                    );
                    outcome.scratch_candidates = candidates;
                    return;
                }
            };
            let has_unknown_cwd = post_processes.iter().any(|p| p.pid > 1 && p.cwd.is_none());

            let expected_claude_user_dir =
                canonicalize_or_keep(&options.claude_tmp_root).join(format!("claude-{}", options.uid));

            for cand in &candidates {
                if !is_safe_scratch_tree_dir(&cand.path, &expected_claude_user_dir) {
                    continue;
                }
                let canonical_cand = canonicalize_or_keep(&cand.path);
                let occupied = has_unknown_cwd
                    || post_processes.iter().any(|p| {
                        p.cwd
                            .as_deref()
                            .is_some_and(|cwd| cwd.starts_with(&cand.path) || cwd.starts_with(&canonical_cand))
                    });
                if occupied {
                    outcome.skipped_occupied_scratch_paths.push(cand.path.clone());
                    tracing::info!(
                        target: TRACE_TARGET,
                        kind = "scratch_tree",
                        mode = mode.as_str(),
                        action = "skipped_occupied",
                        path = %cand.path.display(),
                        age_secs = cand.age_secs,
                        run = %cand.run_id,
                        workspace = %cand.workspace,
                        reason = %cand.reason,
                        "orphan_reaper: keeping scratch tree because a live process still occupies it or has unknown cwd"
                    );
                    continue;
                }

                match std::fs::remove_dir_all(&cand.path) {
                    Ok(()) => {
                        outcome.deleted_scratch_paths.push(cand.path.clone());
                        tracing::info!(
                            target: TRACE_TARGET,
                            kind = "scratch_tree",
                            mode = mode.as_str(),
                            action = "deleted",
                            path = %cand.path.display(),
                            age_secs = cand.age_secs,
                            run = %cand.run_id,
                            workspace = %cand.workspace,
                            reason = %cand.reason,
                            "orphan_reaper: deleted orphaned workspace scratch tree"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: TRACE_TARGET,
                            kind = "scratch_tree",
                            mode = mode.as_str(),
                            action = "delete_failed",
                            path = %cand.path.display(),
                            age_secs = cand.age_secs,
                            run = %cand.run_id,
                            workspace = %cand.workspace,
                            reason = %cand.reason,
                            error = %err,
                            "orphan_reaper: failed to delete orphaned workspace scratch tree"
                        );
                    }
                }
            }
            outcome.scratch_candidates = candidates;
        }
    }
}

fn build_workspace_and_scratch_targets(
    cube_workspaces: &[CubeWorkspaceStatus],
    protected_workspace_ids: &HashSet<String>,
    protected_workspace_paths: &HashSet<PathBuf>,
    bazel_servers: &[&LiveProcess],
    options: &ReaperScanOptions,
) -> (Vec<CwdTarget>, Vec<ScratchTreeCandidate>) {
    let mut cwd_targets: Vec<CwdTarget> = Vec::new();
    let mut seen_cwd_dirs: HashSet<PathBuf> = HashSet::new();
    let mut scratch_candidates: Vec<ScratchTreeCandidate> = Vec::new();
    let mut seen_scratch_dirs: HashSet<PathBuf> = HashSet::new();

    let expected_claude_user_dir =
        canonicalize_or_keep(&options.claude_tmp_root).join(format!("claude-{}", options.uid));

    let known_workspace_ids: HashSet<&str> = cube_workspaces.iter().map(|w| w.workspace_id.as_str()).collect();
    let mut pool_roots: Vec<PathBuf> = Vec::new();
    for ws in cube_workspaces {
        if let Some(parent) = ws.workspace_path.parent() {
            let canonical_parent = canonicalize_or_keep(parent);
            if !pool_roots.contains(&canonical_parent) {
                pool_roots.push(canonical_parent);
            }
        }
    }
    for extra in &options.extra_workspace_roots {
        let canonical_extra = canonicalize_or_keep(extra);
        if !pool_roots.contains(&canonical_extra) {
            pool_roots.push(canonical_extra);
        }
    }

    let guards = CwdTargetGuards {
        pool_roots: &pool_roots,
        claude_user_dir: &expected_claude_user_dir,
    };

    // A. Staged `.removing-<workspace_id>` directories under Cube pool roots.
    for pool_root in &pool_roots {
        let Ok(entries) = std::fs::read_dir(pool_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(orig_workspace_id) = name.strip_prefix(".removing-") else {
                continue;
            };
            if orig_workspace_id.is_empty() {
                continue;
            }

            let staged_path = entry.path();
            let orig_path = pool_root.join(orig_workspace_id);

            // Processes whose cwd is inside `.removing-<id>` itself are always
            // orphaned: Cube renames a workspace under the repo lock only after
            // reserving its removal, and no live run starts inside `.removing-*`.
            push_cwd_target(
                &mut cwd_targets,
                &mut seen_cwd_dirs,
                &staged_path,
                &guards,
                CwdTargetMeta {
                    workspace: orig_workspace_id,
                    run_id: "unattributed",
                    reason: format!(
                        "working directory inside staged removal workspace {}",
                        staged_path.display()
                    ),
                    signal_eligible: true,
                },
            );

            // Only follow Bazel output base and `<orig_path>`'s Claude scratch
            // tree when `<orig_workspace_id>` has NOT been re-minted.
            let orig_reused = std::fs::symlink_metadata(&orig_path).is_ok()
                || known_workspace_ids.contains(orig_workspace_id)
                || protected_workspace_ids.contains(orig_workspace_id)
                || protected_workspace_paths.contains(&canonicalize_or_keep(&orig_path));
            if !orig_reused {
                for out_base in discover_bazel_output_bases(&staged_path, Some(&orig_path), bazel_servers) {
                    if !protected_workspace_paths.contains(&out_base) {
                        push_cwd_target(
                            &mut cwd_targets,
                            &mut seen_cwd_dirs,
                            &out_base,
                            &guards,
                            CwdTargetMeta {
                                workspace: orig_workspace_id,
                                run_id: "unattributed",
                                reason: format!(
                                    "working directory inside Bazel output base {} of removed workspace {orig_workspace_id}",
                                    out_base.display()
                                ),
                                signal_eligible: true,
                            },
                        );
                    }
                }
                for scratch in
                    workspace_procs::claude_scratchpad_roots_in(&options.claude_tmp_root, options.uid, &orig_path)
                {
                    push_cwd_target(
                        &mut cwd_targets,
                        &mut seen_cwd_dirs,
                        &scratch,
                        &guards,
                        CwdTargetMeta {
                            workspace: orig_workspace_id,
                            run_id: "unattributed",
                            reason: format!(
                                "working directory inside Claude scratch tree {} of removed workspace {orig_workspace_id}",
                                scratch.display()
                            ),
                            signal_eligible: true,
                        },
                    );
                    maybe_push_scratch_candidate(
                        &mut scratch_candidates,
                        &mut seen_scratch_dirs,
                        &scratch,
                        &expected_claude_user_dir,
                        orig_workspace_id,
                        "none",
                        format!(
                            "Claude scratch tree of staged removal workspace {}",
                            staged_path.display()
                        ),
                    );
                }
            }
        }
    }

    // B. Registered Cube workspaces that are free and unprotected.
    //    Legitimate processes (such as Cube's `jj status`, a human shell, or an
    //    editor) can run in a free workspace, and a workspace can be claimed
    //    between Cube's listing and the process scan. Report cwd-only matches
    //    without signalling, and never delete a scratch tree on the strength of
    //    the free state alone.
    for ws in cube_workspaces {
        if ws.state != "free"
            || ws.lease_id.is_some()
            || protected_workspace_ids.contains(&ws.workspace_id)
            || protected_workspace_paths.contains(&canonicalize_or_keep(&ws.workspace_path))
            || protected_workspace_paths.contains(&ws.workspace_path)
        {
            continue;
        }

        let attributed_run = ws.last_task.as_deref().filter(|s| !s.is_empty()).unwrap_or("none");

        push_cwd_target(
            &mut cwd_targets,
            &mut seen_cwd_dirs,
            &ws.workspace_path,
            &guards,
            CwdTargetMeta {
                workspace: &ws.workspace_id,
                run_id: attributed_run,
                reason: format!(
                    "working directory inside free workspace {} ({})",
                    ws.workspace_id,
                    ws.workspace_path.display()
                ),
                signal_eligible: false,
            },
        );

        for out_base in discover_bazel_output_bases(&ws.workspace_path, None, bazel_servers) {
            if !protected_workspace_paths.contains(&out_base) {
                push_cwd_target(
                    &mut cwd_targets,
                    &mut seen_cwd_dirs,
                    &out_base,
                    &guards,
                    CwdTargetMeta {
                        workspace: &ws.workspace_id,
                        run_id: attributed_run,
                        reason: format!(
                            "working directory inside Bazel output base {} of free workspace {}",
                            out_base.display(),
                            ws.workspace_id
                        ),
                        signal_eligible: false,
                    },
                );
            }
        }

        for scratch in
            workspace_procs::claude_scratchpad_roots_in(&options.claude_tmp_root, options.uid, &ws.workspace_path)
        {
            push_cwd_target(
                &mut cwd_targets,
                &mut seen_cwd_dirs,
                &scratch,
                &guards,
                CwdTargetMeta {
                    workspace: &ws.workspace_id,
                    run_id: attributed_run,
                    reason: format!(
                        "working directory inside Claude scratch tree {} of free workspace {}",
                        scratch.display(),
                        ws.workspace_id
                    ),
                    signal_eligible: false,
                },
            );
        }
    }

    scratch_candidates.sort_by(|a, b| a.path.cmp(&b.path));
    (cwd_targets, scratch_candidates)
}

struct CwdTargetGuards<'a> {
    pool_roots: &'a [PathBuf],
    claude_user_dir: &'a Path,
}

struct CwdTargetMeta<'a> {
    workspace: &'a str,
    run_id: &'a str,
    reason: String,
    signal_eligible: bool,
}

fn push_cwd_target(
    cwd_targets: &mut Vec<CwdTarget>,
    seen: &mut HashSet<PathBuf>,
    raw_dir: &Path,
    guards: &CwdTargetGuards<'_>,
    meta: CwdTargetMeta<'_>,
) {
    for candidate in [raw_dir.to_path_buf(), canonicalize_or_keep(raw_dir)] {
        if !is_safe_cwd_sweep_dir(&candidate, guards.pool_roots, guards.claude_user_dir) {
            continue;
        }
        if seen.insert(candidate.clone()) {
            cwd_targets.push(CwdTarget {
                dir: candidate,
                workspace: meta.workspace.to_owned(),
                run_id: meta.run_id.to_owned(),
                reason: meta.reason.clone(),
                signal_eligible: meta.signal_eligible,
            });
        }
    }
}

fn maybe_push_scratch_candidate(
    scratch_candidates: &mut Vec<ScratchTreeCandidate>,
    seen: &mut HashSet<PathBuf>,
    scratch_path: &Path,
    expected_claude_user_dir: &Path,
    workspace: &str,
    run_id: &str,
    reason: String,
) {
    if !is_safe_scratch_tree_dir(scratch_path, expected_claude_user_dir) {
        return;
    }
    let canonical = canonicalize_or_keep(scratch_path);
    if !seen.insert(canonical) {
        return;
    }
    let age_secs = directory_age_secs(scratch_path);
    scratch_candidates.push(ScratchTreeCandidate {
        path: scratch_path.to_path_buf(),
        age_secs,
        run_id: run_id.to_owned(),
        workspace: workspace.to_owned(),
        reason,
    });
}

fn is_safe_cwd_sweep_dir(dir: &Path, pool_roots: &[PathBuf], claude_user_dir: &Path) -> bool {
    if !dir.is_absolute() || dir.components().count() < 3 {
        return false;
    }
    if claude_user_dir.starts_with(dir) {
        return false;
    }
    if pool_roots.iter().any(|root| root.starts_with(dir)) {
        return false;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let canonical_home = canonicalize_or_keep(&home);
        if canonical_home.starts_with(dir)
            || canonicalize_or_keep(&home.join(".local/share/cube/workspaces")).starts_with(dir)
        {
            return false;
        }
    }
    true
}

fn is_safe_scratch_tree_dir(path: &Path, expected_claude_user_dir: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if canonicalize_or_keep(parent) != *expected_claude_user_dir {
        return false;
    }
    let Some(slug) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    slug.starts_with('-') && slug.chars().any(|c| c.is_ascii_alphanumeric())
}

fn directory_age_secs(path: &Path) -> u64 {
    std::fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn discover_bazel_output_bases(
    workspace_path: &Path,
    extra_server_identity: Option<&Path>,
    bazel_servers: &[&LiveProcess],
) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(base) = workspace_procs::bazel::output_base_from_symlink(workspace_path) {
        bases.push(canonicalize_or_keep(&base));
    }
    let ws_canon = canonicalize_or_keep(workspace_path);
    let extra_canon = extra_server_identity.map(canonicalize_or_keep);
    for server in bazel_servers {
        if let Some(server_ws) = workspace_procs::bazel::server_workspace_directory(server) {
            let server_ws = canonicalize_or_keep(&server_ws);
            let matches = server_ws.starts_with(&ws_canon)
                || extra_canon.as_ref().is_some_and(|extra| server_ws.starts_with(extra));
            if matches && let Some(base) = workspace_procs::bazel::server_output_base(server) {
                let canon_base = canonicalize_or_keep(&base);
                if !bases.contains(&canon_base) {
                    bases.push(canon_base);
                }
            }
        }
    }
    bases
}

fn is_active_bg_coordinator_process(
    proc: &LiveProcess,
    by_pid: &HashMap<i32, &LiveProcess>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
    active_bg_token: Option<&str>,
) -> bool {
    let Some(bg_token) = active_bg_token else {
        return false;
    };
    ancestry_pids(proc.pid, by_pid).into_iter().any(|ancestor_pid| {
        direct_identities
            .get(&ancestor_pid)
            .and_then(|id| id.spawn_token.as_deref())
            == Some(bg_token)
    })
}

fn is_unconditionally_protected(
    proc: &LiveProcess,
    by_pid: &HashMap<i32, &LiveProcess>,
    caller_protected: &HashSet<i32>,
    helper_parent: Option<i32>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
    active_bg_token: Option<&str>,
) -> bool {
    if proc.pid <= 1 || caller_protected.contains(&proc.pid) {
        return true;
    }
    // Warm Bazel servers are spared unconditionally — even when they inherited
    // a finished worker's `BOSS_RUN_ID`.
    if workspace_procs::bazel::is_bazel_server(proc) {
        return true;
    }
    // Boss's own tmux server daemon is never a candidate.
    if is_boss_tmux_daemon(proc, direct_identities) {
        return true;
    }
    // Sibling helpers of the caller are spared unless they directly carry a
    // worker's `BOSS_RUN_ID`.
    if helper_parent == Some(proc.ppid)
        && direct_identities
            .get(&proc.pid)
            .and_then(|id| id.run_id.as_ref())
            .is_none()
    {
        return true;
    }
    // Active background coordinator session and its descendant tools.
    if is_active_bg_coordinator_process(proc, by_pid, direct_identities, active_bg_token) {
        return true;
    }
    false
}

fn is_boss_tmux_daemon(proc: &LiveProcess, direct_identities: &HashMap<i32, ProcessIdentity>) -> bool {
    let is_tmux = proc.command == "tmux"
        || proc
            .argv
            .first()
            .and_then(|a| Path::new(a).file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|name| name == "tmux" || name.starts_with("tmux"));
    if !is_tmux {
        return false;
    }
    // A private tmux server started *by* a worker inside its tool shell carries
    // that worker's `BOSS_RUN_ID`. Any unattributed tmux server (Boss's own
    // `-L boss` daemon or a developer's interactive tmux server) has none.
    direct_identities
        .get(&proc.pid)
        .and_then(|id| id.run_id.as_ref())
        .is_none()
}

fn effective_run_id_for_process(
    proc: &LiveProcess,
    by_pid: &HashMap<i32, &LiveProcess>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
    seeded_live_pid_runs: &HashMap<i32, String>,
) -> Option<String> {
    for ancestor_pid in ancestry_pids(proc.pid, by_pid) {
        if let Some(run_id) = direct_identities.get(&ancestor_pid).and_then(|id| id.run_id.as_ref()) {
            return Some(run_id.clone());
        }
        if let Some(run_id) = seeded_live_pid_runs.get(&ancestor_pid) {
            return Some(run_id.clone());
        }
        if ancestor_pid != proc.pid
            && let Some(ancestor) = by_pid.get(&ancestor_pid)
            && is_boss_tmux_daemon(ancestor, direct_identities)
        {
            // Never propagate attribution across Boss's shared tmux daemon.
            break;
        }
    }
    None
}

fn classify_run_id(
    work_db: &WorkDb,
    run_id: &str,
    cube_workspaces: &[CubeWorkspaceStatus],
    active_cube_leases: &HashSet<String>,
    by_pid: &HashMap<i32, &LiveProcess>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
) -> RunClassification {
    // Unknown `BOSS_RUN_ID` -> belongs to another engine (e.g. an isolated test
    // fixture on this machine) or an unrecognised caller. Never touch it.
    let Ok(execution) = work_db.get_execution(run_id) else {
        return RunClassification::Protected;
    };
    if !execution.status.is_terminal() {
        return RunClassification::Protected;
    }
    if !execution_is_local(work_db, run_id) {
        return RunClassification::Protected;
    }
    if let Some(lease_id) = execution.cube_lease_id.as_deref()
        && active_cube_leases.contains(lease_id)
    {
        // Still holds an active Cube lease; `workspace_lease_release` owns it.
        return RunClassification::Protected;
    }
    if recorded_worker_pid_still_alive(work_db, run_id, by_pid, direct_identities) {
        // Recorded pane/shell PID is still alive (for example an inferred-orphaned
        // worker awaiting re-adoption after engine restart). Protect it.
        return RunClassification::Protected;
    }

    let workspace = resolve_execution_workspace_label(&execution, cube_workspaces, None);
    RunClassification::ReapableFinished { workspace }
}

fn execution_is_local(work_db: &WorkDb, execution_id: &str) -> bool {
    match work_db.execution_host_id(execution_id) {
        Ok(None) => true,
        Ok(Some(host)) => host == "local",
        Err(_) => false,
    }
}

fn recorded_worker_pid_still_alive(
    work_db: &WorkDb,
    execution_id: &str,
    by_pid: &HashMap<i32, &LiveProcess>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
) -> bool {
    for (kind, lookup) in [
        ("shell_pid", work_db.latest_local_shell_pid_for_execution(execution_id)),
        (
            "tmux_pane_pid",
            work_db.latest_local_tmux_pane_pid_for_execution(execution_id),
        ),
    ] {
        let recorded = match lookup {
            Ok(pid) => pid,
            Err(err) => {
                tracing::warn!(
                    target: TRACE_TARGET,
                    execution_id,
                    kind,
                    error = %format!("{err:#}"),
                    "orphan_reaper: recorded worker pid lookup failed; treating worker as alive (fail-closed)"
                );
                return true;
            }
        };
        if let Some(recorded) = recorded
            && let Ok(pid) = i32::try_from(recorded)
            && pid > 1
            && by_pid.contains_key(&pid)
        {
            let belongs_to_other_run = direct_identities
                .get(&pid)
                .and_then(|id| id.run_id.as_deref())
                .is_some_and(|actual| actual != execution_id);
            if !belongs_to_other_run {
                return true;
            }
        }
    }
    false
}

fn seed_recorded_worker_pids(
    work_db: &WorkDb,
    execution_id: &str,
    seeded: &mut HashMap<i32, String>,
    by_pid: &HashMap<i32, &LiveProcess>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
) -> Result<()> {
    for recorded in [
        work_db.latest_local_shell_pid_for_execution(execution_id)?,
        work_db.latest_local_tmux_pane_pid_for_execution(execution_id)?,
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(pid) = i32::try_from(recorded) {
            seed_live_pid(seeded, pid, execution_id, by_pid, direct_identities);
        }
    }
    Ok(())
}

fn seed_live_pid(
    seeded: &mut HashMap<i32, String>,
    pid: i32,
    execution_id: &str,
    by_pid: &HashMap<i32, &LiveProcess>,
    direct_identities: &HashMap<i32, ProcessIdentity>,
) {
    if pid <= 1 || !by_pid.contains_key(&pid) {
        return;
    }
    let belongs_to_other_run = direct_identities
        .get(&pid)
        .and_then(|id| id.run_id.as_deref())
        .is_some_and(|actual| actual != execution_id);
    if !belongs_to_other_run {
        seeded.entry(pid).or_insert_with(|| execution_id.to_owned());
    }
}

fn protect_execution_workspace(
    execution: &boss_protocol::WorkExecution,
    protected_ids: &mut HashSet<String>,
    protected_paths: &mut HashSet<PathBuf>,
) {
    if let Some(ws_id) = execution.cube_workspace_id.as_ref().filter(|s| !s.is_empty()) {
        protected_ids.insert(ws_id.clone());
    }
    if let Some(ws_id) = execution.preferred_workspace_id.as_ref().filter(|s| !s.is_empty()) {
        protected_ids.insert(ws_id.clone());
    }
    if let Some(ws_path) = execution.workspace_path.as_deref().filter(|s| !s.is_empty()) {
        record_protected_path(protected_paths, Path::new(ws_path));
    }
}

fn resolve_execution_workspace_label(
    execution: &boss_protocol::WorkExecution,
    cube_workspaces: &[CubeWorkspaceStatus],
    fallback_cwd: Option<&Path>,
) -> String {
    if let Some(ws_id) = execution.cube_workspace_id.as_deref().filter(|s| !s.is_empty()) {
        return ws_id.to_owned();
    }
    if let Some(ws_id) = execution.preferred_workspace_id.as_deref().filter(|s| !s.is_empty()) {
        return ws_id.to_owned();
    }
    if let Some(ws) = cube_workspaces
        .iter()
        .find(|ws| ws.last_task.as_deref() == Some(execution.id.as_str()))
    {
        return ws.workspace_id.clone();
    }
    if let Some(ws_id) = workspace_from_process_cwd(fallback_cwd, cube_workspaces) {
        return ws_id;
    }
    "none".to_owned()
}

fn workspace_from_process_cwd(cwd: Option<&Path>, cube_workspaces: &[CubeWorkspaceStatus]) -> Option<String> {
    let cwd = cwd?;
    cube_workspaces
        .iter()
        .find(|ws| path_is_inside_either_spelling(cwd, &ws.workspace_path))
        .map(|ws| ws.workspace_id.clone())
}

fn active_bg_coordinator_token(work_db: &WorkDb) -> Result<Option<String>> {
    Ok(work_db
        .bg_coordinator_record()?
        .filter(|record| record.is_active() && !record.spawn_token.is_empty())
        .map(|record| record.spawn_token))
}

fn record_protected_path(set: &mut HashSet<PathBuf>, path: &Path) {
    set.insert(path.to_path_buf());
    set.insert(canonicalize_or_keep(path));
}

fn path_is_inside_either_spelling(cwd: &Path, root: &Path) -> bool {
    cwd.starts_with(root) || cwd.starts_with(canonicalize_or_keep(root))
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn ancestry_pids(pid: i32, by_pid: &HashMap<i32, &LiveProcess>) -> Vec<i32> {
    let mut chain = Vec::new();
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if current <= 1 || chain.contains(&current) {
            break;
        }
        chain.push(current);
        match by_pid.get(&current) {
            Some(proc) => current = proc.ppid,
            None => break,
        }
    }
    chain
}

#[cfg(test)]
mod tests;
