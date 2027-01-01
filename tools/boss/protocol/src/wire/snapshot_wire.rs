//! Read-only snapshot / pool-summary wire DTOs surfaced to the debug and
//! admin panels: feature-flag and per-installation setting snapshots, and
//! the workspace / worker pool summary rows. Split out of `wire.rs` (and
//! re-exported from it) purely to keep that module under the file-size
//! limit; these are plain data carriers with no behaviour beyond serde and
//! the shared builder convention.

use serde::{Deserialize, Serialize};

/// Outcome of the live `getQueue` smoke check `boss engine trunk status`
/// runs against a `trunk_queue`-mechanism product's queue, once one exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrunkQueueCheckDto {
    pub ok: bool,
    pub detail: String,
}

/// An open operator decision, independent of the selected product or board filters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OperatorDecisionNotification {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remind_after_secs: Option<u64>,
    pub question_id: String,
    pub text: String,
    pub work_item_id: String,
    pub product_id: String,
    pub label: String,
}

/// Snapshot of one feature flag's static metadata + current value.
/// Mirrors `boss_engine::feature_flags::FeatureFlagSnapshot` so the
/// engine can ship its in-memory snapshot over the wire without
/// translating field-by-field at the call site.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct FeatureFlagSnapshot {
    /// Stable flag identifier (lowercase snake_case). Also the key
    /// the consumer passes to `is_enabled`.
    pub name: String,
    /// Human-readable one-sentence description rendered in the
    /// debug pane.
    pub description: String,
    /// Free-form grouping label used as a section header in the
    /// debug pane (e.g. `"completion"`).
    pub category: String,
    /// What the flag is when the on-disk file has no entry for it.
    /// Rendered as a "default: ON / OFF" hint next to the toggle so
    /// the human can tell what they would revert to.
    pub default_enabled: bool,
    /// Current effective value — what `is_enabled(name)` returns
    /// right now. Equals `default_enabled` when no override exists.
    pub enabled: bool,
    /// Whether the capability backing this flag is present in the
    /// current running build. `None` when the flag has no backing
    /// capability (kill-switch pattern). `Some(false)` when the flag
    /// is enabled but its implementation is absent from this build —
    /// the debug pane shows a warning badge in this state.
    #[serde(default)]
    pub capability_present: Option<bool>,
    /// `true` when the flag is a lifecycle kill switch (typed `KillSwitch` or
    /// a legacy kill switch classified for automatic cleanup). Used by
    /// `bossctl flags list` to summarize disabled and overdue switches.
    #[serde(default)]
    #[builder(default)]
    pub kill_switch: bool,
    /// Whether the flag has an explicit override, as opposed to reading
    /// `default_enabled`. Absent from an engine that predates the field,
    /// which reads as `false`.
    #[serde(default)]
    #[builder(default)]
    pub overridden: bool,
    /// Unix epoch seconds when the flag entered (or was first observed at)
    /// its current effective value. `None` only on payloads from older
    /// engine builds that predate state-duration tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_since_epoch_s: Option<i64>,
    /// `true` when `state_since_epoch_s` is the exact time of the last
    /// effective value change observed by the engine; `false` when it is a
    /// lower bound (when the engine first saw the flag in its current value).
    #[serde(default)]
    #[builder(default)]
    pub state_since_exact: bool,
}

/// Snapshot of one per-installation setting's static metadata + current
/// value. Wire type for `FrontendEvent::SettingsList`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SettingSnapshot {
    /// Stable key (lowercase snake_case). The toggle send path uses
    /// this verbatim as the `key` in `SetSetting`.
    pub key: String,
    /// One-sentence description rendered in the Settings window.
    pub description: String,
    /// Registry default — rendered as a "default: ON/OFF" hint.
    pub default_enabled: bool,
    /// Current effective value.
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

fn default_claude_driver() -> String {
    "claude".to_owned()
}

/// Snapshot of one registered integer per-installation setting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct IntSettingSnapshot {
    /// Stable setting key (e.g. `"coordinator.thread_inactivity_hours"`).
    pub key: String,
    /// Human-readable description rendered in settings UIs.
    pub description: String,
    /// Registry default value.
    pub default_value: i64,
    /// Current persisted (or default) setting value.
    pub value: i64,
    /// Inclusive lower bound enforced by validation and UI controls.
    pub min: i64,
    /// Inclusive upper bound enforced by validation and UI controls.
    pub max: i64,
}

/// Snapshot of one registered string/selection per-installation setting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct StringSettingSnapshot {
    /// Stable setting key (e.g. `"coordinator.model"`).
    pub key: String,
    /// Human-readable description rendered in settings UIs.
    pub description: String,
    /// Registry default value.
    pub default_value: String,
    /// Current persisted (or default) setting value.
    pub value: String,
    /// Preset option values presented by pickers.
    #[serde(default)]
    pub allowed_values: Vec<String>,
    /// Whether custom validated values outside `allowed_values` are accepted.
    #[serde(default)]
    #[builder(default)]
    pub allows_custom: bool,
}

/// Desired versus running model and effort state for one coordinator lane.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorConfigStatus {
    /// Effective desired driver (`"claude"` or `"codex"`). Falls back to
    /// `"claude"` when native chat is off.
    #[serde(default = "default_claude_driver")]
    #[builder(default = default_claude_driver())]
    pub driver: String,
    /// Persisted driver setting (`coordinator.driver`), independent of native-chat gating.
    #[serde(default = "default_claude_driver")]
    #[builder(default = default_claude_driver())]
    pub configured_driver: String,
    /// Effective desired model (environment override when active, else configured setting).
    pub model: String,
    /// Desired reasoning effort level.
    pub effort: String,
    /// Persisted setting value, independent of any environment override.
    pub configured_model: String,
    /// Environment variable overriding `model`, when active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_override_var: Option<String>,
    /// Value supplied by `env_override_var`, when active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_override_value: Option<String>,
    /// Whether a coordinator session is currently running.
    #[serde(default)]
    #[builder(default)]
    pub running: bool,
    /// Driver the currently running session launched with, when `running` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_driver: Option<String>,
    /// Model the currently running session launched with, when `running` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_model: Option<String>,
    /// Effort the currently running session launched with, when `running` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_effort: Option<String>,
    /// True when the running session's driver, model, or effort differs from desired settings.
    #[serde(default)]
    #[builder(default)]
    pub restart_pending: bool,
    /// True when the coordinator is currently evaluating an active event.
    #[serde(default)]
    #[builder(default)]
    pub busy: bool,
    /// Whether this coordinator lane is enabled.
    #[serde(default = "default_true")]
    #[builder(default = true)]
    pub enabled: bool,
    /// True when `coordinator_native_chat` is enabled (required for Codex).
    #[serde(default)]
    #[builder(default)]
    pub native_chat_enabled: bool,
}

/// Combined desired-vs-running configuration snapshot for both coordinators.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinatorsConfigSnapshot {
    pub interactive: CoordinatorConfigStatus,
    pub background: CoordinatorConfigStatus,
}

/// Persisted `[backup.offsite]` configuration. Wire type for
/// `FrontendEvent::OffsiteBackupSettings`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OffsiteBackupSettings {
    pub enabled: bool,
    /// Absolute directory replicated by a sync agent; `None` when unset.
    #[serde(default)]
    pub destination: Option<String>,
    /// Distinct most-recent hours that keep their newest copy.
    pub keep_hourly: u32,
    /// Distinct most-recent days that keep their newest copy.
    pub keep_daily: u32,
    /// Set when the stored section is unparseable; the other fields are
    /// then defaults and a save overwrites the bad section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_error: Option<String>,
}

/// One row of the cube workspace pool, as exposed via
/// `FrontendEvent::WorkspacePoolSummaryResult`. Mirrors
/// `CubeWorkspaceStatus` plus an optional engine-side annotation
/// that maps a workspace's current lease to the execution holding it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkspacePoolEntry {
    pub workspace_id: String,
    pub workspace_path: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leased_at_epoch_s: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_epoch_s: Option<i64>,
    /// The execution id whose row currently records this lease, if
    /// the engine knows about one. Null when cube reports the lease
    /// but the engine has no matching execution row (drift) or the
    /// workspace is idle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
}

/// One engine worker pool's claim summary, as exposed via
/// `FrontendEvent::WorkerPoolSummaryResult`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkerPoolEntry {
    /// Pool name: `"main"`, `"automation"`, or `"review"`.
    pub name: String,
    /// Configured pool capacity (max concurrent slots).
    pub capacity: usize,
    /// Number of currently idle (unclaimed) slots.
    pub idle: usize,
    /// Every currently-claimed slot in this pool.
    pub claims: Vec<WorkerPoolClaimEntry>,
    /// The live interactive-pool concurrency cap (see
    /// `bossctl dispatch concurrency`), set only on the `"main"` pool entry.
    /// `capacity` is the physical 32-slot interactive pool size; this is the
    /// separate, operator-settable ceiling `drain_ready_queue` actually
    /// enforces — without it, a reader sees `capacity: 32` with no way to
    /// tell dispatch is being held at a lower live-worker count. `None` for
    /// the `"automation"` and `"review"` entries, which are not gated by this
    /// cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_cap: Option<usize>,
}

/// One claimed slot within a [`WorkerPoolEntry`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkerPoolClaimEntry {
    pub worker_id: String,
    pub execution_id: String,
    /// The execution's current status, as recorded in the DB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_status: Option<String>,
    /// The work item this execution is running, when resolvable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// True when a `LiveWorkerStateRegistry` entry still backs this
    /// claim. `false` with a terminal `execution_status` means the
    /// claim has outlived its execution — a leak the reconciler should
    /// pick up within `pool_claim_sweep::LEAK_GRACE_SECS`, or a bug in
    /// whatever path terminated the execution if it doesn't.
    pub live: bool,
    /// Set when this claim is work that **spilled** out of its own pool
    /// into another pool's slot, naming the pool it belongs to
    /// (currently only `"automation"`, spilling into an interactive
    /// spill-page slot of the main pool when the automation pool is full).
    ///
    /// `None` for the overwhelming majority of claims: work occupying a
    /// slot of its own pool. Present so per-pool diagnostics stay
    /// truthful — a spilled automation run holds an ordinary `worker-N`
    /// id and would otherwise be indistinguishable from mainline work,
    /// making the main pool look busier than it is and the automation
    /// pool idler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spilled_from_pool: Option<String>,
}

/// Operations under [`crate::FrontendRequest::ResearchWorkspace`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ResearchWorkspaceOperation {
    /// Acquire and position a read-only research workspace lease for an
    /// interactive coordinator research subagent.
    Lease {
        repo: String,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    /// Release an engine-issued coordinator research workspace lease.
    Release { lease_id: String },
}

/// Outcome of [`crate::FrontendRequest::ResearchWorkspace`], carried on
/// [`crate::FrontendEvent::ResearchWorkspaceResult`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResearchWorkspaceOutcome {
    Leased {
        lease_id: String,
        repo_id: String,
        workspace_id: String,
        workspace_path: String,
    },
    Released {
        lease_id: String,
    },
}
