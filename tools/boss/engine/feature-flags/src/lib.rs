//! Toggleable feature flags for optional / risk-bearing engine
//! behaviours.
//!
//! Background: incident 001 (`docs/postmortems/incident-001-pr-fan-out.md`)
//! action item #5. Any engine behaviour that is optional-for-correctness
//! and carries non-trivial blast radius when wrong should be gated by a
//! flag the human can flip from a debug pane without rebuilding the
//! engine. The first such flag is `detect_pr_cold_fallback`, which
//! gates the `detect_pr` fallback that mis-attributed sibling-worker
//! PRs in the incident.
//!
//! ## Adding a flag
//!
//! Declare typed values with [`declare_flags!`] in the owning crate, join its
//! `FLAG_DECLARATION` in the app registry, and query `is_enabled(&SOME_FLAG)`.
//! See `tools/boss/engine/feature-flags/README.md` for lifecycle kinds.
//!
//! ## File format and race semantics
//!
//! The store mirrors the registry to a TOML file under the engine's
//! state root (`~/Library/Application Support/Boss/feature-flags.toml`
//! in production; a temp dir in tests). The file shape is one
//! key-value pair per flag, with the key being the flag name:
//!
//! ```toml
//! detect_pr_cold_fallback = true
//! ```
//!
//! Writes go through a temp-then-rename so a partial write is never
//! visible to a concurrent reader. The engine reads on boot (via
//! [`FeatureFlagsStore::load`]) and after every set (no race window:
//! the set call updates the in-memory map and then writes; readers see
//! the new value the instant the set call returns). Flags that are
//! absent from the file fall back to their registry default — so
//! removing a stale entry from the file is benign, and adding a new
//! flag does not require migrating existing installs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

mod experiment_history;
mod expiry;
mod typed;
mod watch;
pub use experiment_history::ExperimentSwitchTime;
pub use expiry::*;
pub use typed::*;
mod experiment_key;
pub use experiment_key::{ExperimentKey, KnownExperimentKey, RetiredExperimentKey, UnknownExperimentKey};
mod experiments;
pub use experiments::{
    ApplicableDrivers, BATCHED_SEARCH_EXPERIMENT, EXPERIMENT_FLAG_CATEGORY, EXPERIMENTS, ExperimentArm,
    ExperimentArmSet, ExperimentFocus, ExperimentLane, ExperimentListState, ExperimentListing, ExperimentPrimaryMetric,
    ExperimentRunPredicate, ExperimentSpec, ExperimentState, GuardrailSample, QualificationSource, RETIRED_EXPERIMENTS,
    RetiredExperiment, RetiredExperimentOutcome, SLIM_WORKER_BRIEF_EXPERIMENT, TREATMENT_BUCKET_LIMIT,
    WORKER_AUTOCOMPACT_EXPERIMENT, ab_split_flag_name, assign_arm, experiment_applicable_drivers,
    experiment_reporting_focus, experiment_run_predicate, experiment_spec, experiment_state, experiment_version,
    is_retired_experiment, is_token_experiment_flag, is_valid_key, list_experiments, primary_metric_for_stage,
    resolve_arms, resolve_arms_for_driver, resolve_arms_for_launch, resolve_coordinator_arms, retired_experiment,
};
mod route_trials;
pub use flags::*;
pub use route_trials::{
    Products, ROUTE_TRIALS, Repos, RouteTrialSpec, TrialCandidate, TrialEligibility, TrialGuardrails,
    TrialRootEligibility, assign_trial_arm, route_trial_spec, trial_state,
};

/// Local registries for tests that must not borrow production flag or
/// experiment entries as fixtures. Always compiled so dependent crates can
/// use the same constructors.
pub mod test_support;

/// One feature flag entry in the registry. The registry is the
/// source of truth for which flags exist and what their defaults are; the
/// on-disk TOML file only overrides defaults for flags the human has
/// touched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeatureFlagSpec {
    /// Stable identifier used both as the TOML key and the consumer
    /// lookup key. Lowercase snake_case.
    pub name: &'static str,
    /// One-sentence description rendered in the debug pane.
    pub description: &'static str,
    /// Free-form grouping label rendered as a section header in the
    /// debug pane. Use existing categories where possible to keep the
    /// UI tidy. Current categories: `"completion"`.
    pub category: &'static str,
    /// What the flag is when nothing in the on-disk file overrides it.
    /// Default ON unless the flag is gating a known-risky path that
    /// the human should be able to disable but not the other way
    /// around — see the README's safety contract.
    pub default_enabled: bool,
    /// Optional identifier of the capability that implements this
    /// flag's behaviour. `None` for pure kill-switch flags whose code
    /// is always compiled in. When set, the flag system detects if the
    /// operator enables the flag in a build that doesn't include the
    /// implementation and surfaces a warning.
    pub capability_id: Option<&'static str>,
}

/// Per-file flags: one module per `src/flags/<name>.rs`, collected into
/// `GENERATED` (and `GENERATED_COMPANIONS` / `GENERATED_EXPERIMENTS` /
/// `GENERATED_TRIALS`) by the build (Bazel genrule, or `build.rs` under Cargo).
pub mod flags {
    include!(env!("BOSS_FEATURE_FLAGS_GENERATED_RS"));
}

/// Every registered flag, in debug-pane order: per-file flags (including
/// companion flags declared by experiment files) sorted by rank, ties broken
/// by name. Read them at the consumer
/// site with [`FeatureFlagsStore::is_enabled`]. Derefs to `[FeatureFlagSpec]`,
/// so callers use it as a slice (`REGISTRY.iter()`, `.len()`).
pub static REGISTRY: std::sync::LazyLock<Vec<FeatureFlagSpec>> =
    std::sync::LazyLock::new(|| rank_flags(flags::GENERATED, flags::GENERATED_COMPANIONS));

fn rank_flags(generated: &[(u32, FeatureFlagSpec)], companions: &[&[(u32, FeatureFlagSpec)]]) -> Vec<FeatureFlagSpec> {
    let mut ranked = generated.to_vec();
    for entries in companions {
        ranked.extend_from_slice(entries);
    }
    ranked.sort_by(|(rank_a, a), (rank_b, b)| rank_a.cmp(rank_b).then_with(|| a.name.cmp(b.name)));
    ranked.into_iter().map(|(_, spec)| spec).collect()
}

/// Every experiment, ordered by lane priority: when two experiments in one lane
/// are both splitting, the one with the lower priority runs and the other is
/// held. An experiment treating every family does not hold the lane. Collects
/// per-file experiments (`pub const EXPERIMENT` and `EXPERIMENT_PRIORITY` in a
/// `src/flags/` file); ties break by key.
pub static EXPERIMENT_REGISTRY: std::sync::LazyLock<Vec<ExperimentSpec>> =
    std::sync::LazyLock::new(|| rank_experiments(flags::GENERATED_EXPERIMENTS));

/// Orders experiments by explicit priority, ties by key.
fn rank_experiments(entries: &[(u32, ExperimentSpec)]) -> Vec<ExperimentSpec> {
    let mut ranked = entries.to_vec();
    ranked.sort_by(|(a, spec_a), (b, spec_b)| a.cmp(b).then_with(|| spec_a.key.cmp(spec_b.key)));
    ranked.into_iter().map(|(_, spec)| spec).collect()
}

/// Every declared trial, ordered by lane priority: when two trials are both
/// on, the one with the lower priority splits in [`ExperimentLane::Routing`]
/// and the other is held. Collects per-file trials (`pub const TRIAL` and
/// `TRIAL_PRIORITY` in a `src/flags/` file); ties break by key.
pub static ROUTE_TRIAL_REGISTRY: std::sync::LazyLock<Vec<RouteTrialSpec>> =
    std::sync::LazyLock::new(|| rank_trials(flags::GENERATED_TRIALS));

/// Orders trials by explicit priority, ties by key.
fn rank_trials(entries: &[(u32, RouteTrialSpec)]) -> Vec<RouteTrialSpec> {
    let mut ranked = entries.to_vec();
    ranked.sort_by(|(a, spec_a), (b, spec_b)| a.cmp(b).then_with(|| spec_a.key.cmp(spec_b.key)));
    ranked.into_iter().map(|(_, spec)| spec).collect()
}

/// Kill switch for the provider-quota background sampler. See the registry
/// entry. App-driven probes persist regardless of this flag.
pub const DRIVER_QUOTA_BACKGROUND_SAMPLE_FLAG: &str = "driver_quota_background_sample";

/// Whether just-in-time conflict resolution is on for every PR.
///
/// The value is a pure function of the deferral flag. It is also written onto
/// each `conflict_resolutions` row at detection time so the row records
/// whether the conflict was deferred when it was detected, even if the flag
/// later changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictDeferralArm {
    /// Deferral is off: every conflict is resolved on detection.
    Off,
    /// The conflict is recorded and resolved only once the PR is otherwise
    /// ready to merge or a human asks.
    Deferred,
}

impl ConflictDeferralArm {
    /// Map the deferral flag onto whether conflicts wait. With deferral on,
    /// every PR is deferred.
    pub fn assign(deferral_enabled: bool) -> Self {
        if deferral_enabled { Self::Deferred } else { Self::Off }
    }

    /// Whether a conflict waits for the PR to be ready.
    pub fn defers(self) -> bool {
        matches!(self, Self::Deferred)
    }

    /// Stable value for the ledger's `deferral_arm` column. `None` while
    /// deferral is off, so rows written with the flag off stay unlabelled.
    pub fn ledger_label(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Deferred => Some("deferred"),
        }
    }
}

/// Snapshot of one flag's current state for the wire / debug pane.
/// Mirrors the protocol type one-for-one so the engine can return the
/// in-memory state without copying field-by-field at the call site.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct FeatureFlagSnapshot {
    pub name: String,
    pub description: String,
    pub category: String,
    pub default_enabled: bool,
    pub enabled: bool,
    /// `None` when the flag has no backing capability (kill-switch
    /// pattern — code is always compiled in). `Some(true)` when the
    /// capability is registered. `Some(false)` when the flag declares
    /// a capability but that capability is absent from this build.
    pub capability_present: Option<bool>,
    /// Whether this flag has an explicit override (an entry in the on-disk
    /// file) rather than reading its registry default; `bossctl flags unset`
    /// clears it.
    #[builder(default)]
    pub overridden: bool,
    /// Unix epoch seconds when the flag entered (or was first observed at)
    /// its current effective value.
    pub state_since_epoch_s: Option<i64>,
    /// `true` when `state_since_epoch_s` is the exact time of the last
    /// effective value change observed by the engine; `false` when it is a
    /// lower bound (when the engine first saw the flag at its current value).
    #[builder(default)]
    pub state_since_exact: bool,
}

/// Thread-safe registry of capability IDs that are present in the
/// current running build. Code that provides a flag's backing feature
/// registers its capability ID here; the flag system uses this to
/// detect when the operator enables a flag whose implementation is
/// absent and surface a warning.
///
/// Two registration paths:
/// - Engine-side: call [`CapabilityRegistry::register`] during engine
///   startup for capabilities compiled into the engine binary.
/// - App-side: the macOS app sends a `RegisterCapabilities` RPC after
///   session establishment, reporting its compiled-in capabilities;
///   the engine calls [`CapabilityRegistry::replace_all`] on receipt.
pub struct CapabilityRegistry {
    present: Mutex<HashSet<String>>,
}

impl CapabilityRegistry {
    pub fn new() -> Self {
        Self {
            present: Mutex::new(HashSet::new()),
        }
    }

    /// Register `id` as present in this build. Idempotent.
    pub fn register(&self, id: &str) {
        self.present
            .lock()
            .expect("capability-registry lock poisoned")
            .insert(id.to_owned());
    }

    /// Replace the entire capability set with `ids`. Called by the
    /// `RegisterCapabilities` RPC handler when the app reconnects.
    pub fn replace_all(&self, ids: impl IntoIterator<Item = String>) {
        let mut guard = self.present.lock().expect("capability-registry lock poisoned");
        guard.clear();
        for id in ids {
            guard.insert(id);
        }
    }

    /// Returns `true` if `id` is currently registered as present.
    pub fn is_present(&self, id: &str) -> bool {
        self.present
            .lock()
            .expect("capability-registry lock poisoned")
            .contains(id)
    }
}

impl Default for CapabilityRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// On-disk file shape. Loose mapping of `flag_name -> bool` so missing
/// entries fall back to the registry default and unknown entries are
/// ignored (forward-compat with older engine builds that don't know
/// about a newly-added flag yet).
#[derive(Debug, Default, Serialize, Deserialize)]
struct FileShape {
    #[serde(flatten)]
    flags: HashMap<String, bool>,
}

/// Persisted timestamp of when a flag entered (or was first observed at) its
/// current effective value. Stored in a sibling `*-state.toml` sidecar so
/// `feature-flags.toml` stays a flat `flag_name = bool` mapping for older
/// engine builds and external hook scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FlagStateRecord {
    enabled: bool,
    since_epoch_secs: i64,
    exact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PersistedExperimentState {
    Off,
    Held,
    Split,
    All,
}

impl From<ExperimentState> for PersistedExperimentState {
    fn from(state: ExperimentState) -> Self {
        match state {
            ExperimentState::Off => Self::Off,
            ExperimentState::Held { .. } => Self::Held,
            ExperimentState::Split => Self::Split,
            ExperimentState::All => Self::All,
        }
    }
}

/// Persisted timestamp of when an experiment entered (or was first observed at)
/// its current effective state (`off`, `held`, `split`, or `all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExperimentStateRecord {
    pub(crate) state: PersistedExperimentState,
    pub(crate) since_epoch_secs: i64,
    pub(crate) exact: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFileShape {
    #[serde(default)]
    flags: BTreeMap<String, FlagStateRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    experiments: BTreeMap<String, ExperimentStateRecord>,
}

#[derive(Clone)]
struct Clock(Arc<dyn Fn() -> i64 + Send + Sync>);

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clock(..)")
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self(Arc::new(wall_epoch_secs))
    }
}

fn wall_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn state_path_for(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let stem = path.file_stem()?.to_string_lossy();
    Some(path.with_file_name(format!("{stem}-state.toml")))
}

/// Mutable runtime state of [`FeatureFlagsStore`], kept under a single mutex
/// so override values, state-since records, change generations, and replica
/// snapshot generations always update atomically with no lock-ordering hazards.
#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
struct StoreState {
    watchers: HashMap<String, tokio::sync::watch::Sender<(bool, u64)>>,
    overrides: HashMap<String, bool>,
    state_since: HashMap<String, FlagStateRecord>,
    experiment_state_since: HashMap<String, ExperimentStateRecord>,
    generations: HashMap<String, u64>,
    /// Monotonic snapshot counter seeded from the wall clock in microseconds
    /// and advanced on every persisted write (and `load`), so remote spokes
    /// reject stale snapshots that arrive out of order — including pre-restart
    /// commands replayed after a hub restart.
    snapshot_generation: u64,
}

impl Default for StoreState {
    fn default() -> Self {
        Self {
            watchers: HashMap::new(),
            overrides: HashMap::new(),
            state_since: HashMap::new(),
            experiment_state_since: HashMap::new(),
            generations: HashMap::new(),
            snapshot_generation: wall_clock_snapshot_generation(),
        }
    }
}

fn wall_clock_snapshot_generation() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |duration| u64::try_from(duration.as_micros()).unwrap_or(u64::MAX))
        .max(1)
}

fn bump_snapshot_generation(current: &mut u64) {
    *current = current.saturating_add(1).max(wall_clock_snapshot_generation());
}

/// Specs and typed kill-switch names this store resolves against.
#[derive(Clone, Debug)]
struct FlagCatalog {
    flags: Vec<FeatureFlagSpec>,
    /// Typed `KillSwitch` names from the final program's joined declarations.
    /// Legacy kill switches are classified by `expiry::CLASSIFIED_LEGACY_KILL_SWITCHES`.
    typed_kill_switches: HashSet<&'static str>,
}

/// Thread-safe store. Holds an in-memory map of overrides keyed by
/// flag name; falls back to the registry default for any flag not in
/// the map. Backed by a TOML file the engine reads at boot and
/// rewrites on every `set`.
#[derive(Debug)]
pub struct FeatureFlagsStore {
    path: PathBuf,
    inner: Mutex<StoreState>,
    catalog: FlagCatalog,
    experiments: Vec<ExperimentSpec>,
    clock: Clock,
}

impl FeatureFlagsStore {
    /// Build a store rooted at the given file path, using the production
    /// flag and experiment registries. The file does NOT have to exist yet
    /// — first call to [`Self::load`] tolerates a missing file and returns
    /// an empty override set.
    pub fn new(path: PathBuf) -> Self {
        Self::with_registries(path, REGISTRY.clone(), EXPERIMENT_REGISTRY.clone())
    }

    /// Build a store that resolves names against `flags` and `experiments`
    /// instead of the production registries. Tests that exercise generic
    /// store behaviour pass local specs so retiring a production entry
    /// cannot break them.
    pub fn with_registries(path: PathBuf, flags: Vec<FeatureFlagSpec>, experiments: Vec<ExperimentSpec>) -> Self {
        Self {
            path,
            inner: Mutex::new(StoreState::default()),
            catalog: FlagCatalog {
                flags,
                typed_kill_switches: HashSet::new(),
            },
            experiments,
            clock: Clock::default(),
        }
    }

    /// Record the typed `KillSwitch` names from the final program's joined
    /// declarations. Only these names and the classified legacy switches are
    /// eligible for automatic expiry.
    pub fn with_typed_kill_switches(mut self, names: impl IntoIterator<Item = &'static str>) -> Self {
        self.catalog.typed_kill_switches = names.into_iter().collect();
        self
    }

    /// Override the wall clock used for recording state-since timestamps.
    /// Intended for deterministic tests.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = Clock(clock);
        self
    }

    /// A store at `path` that uses this store's registries and clock.
    pub fn with_path(&self, path: PathBuf) -> Self {
        Self {
            clock: self.clock.clone(),
            catalog: self.catalog.clone(),
            ..Self::with_registries(path, self.catalog.flags.clone(), self.experiments.clone())
        }
    }

    /// Flag specs this store resolves against.
    pub fn flag_specs(&self) -> &[FeatureFlagSpec] {
        &self.catalog.flags
    }

    /// Names the final program declared as typed `KillSwitch`es.
    pub fn typed_kill_switches(&self) -> &HashSet<&'static str> {
        &self.catalog.typed_kill_switches
    }

    /// Experiment specs this store resolves against.
    pub fn experiment_specs(&self) -> &[ExperimentSpec] {
        &self.experiments
    }

    /// Convenience: derive the default file path from the Boss state
    /// root (i.e. the directory holding `state.db`). Used by `app.rs`
    /// at boot.
    pub fn default_path(state_root: &Path) -> PathBuf {
        state_root.join("feature-flags.toml")
    }

    /// Path the store reads/writes for flag overrides. Test-only callers can inspect it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path to the sibling TOML file that persists per-flag state-since timestamps.
    pub fn state_path(&self) -> Option<PathBuf> {
        state_path_for(&self.path)
    }

    fn now_epoch_secs(&self) -> i64 {
        (self.clock.0)()
    }

    /// Current on-disk override map as TOML bytes. A missing file is empty
    /// (every flag at its registry default). Used to ship a replica to remote
    /// workers so PreToolUse hooks honour live kill-switch toggles.
    pub fn toml_bytes(&self) -> Result<Vec<u8>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err).with_context(|| format!("read feature flags file: {}", self.path.display())),
        }
    }

    /// Atomically snapshot the current override file bytes together with a
    /// monotonic generation number. Holding `self.inner` ensures the returned
    /// generation matches the bytes on disk across concurrent `set`/`unset`
    /// calls.
    pub fn snapshot_toml(&self) -> Result<(u64, Vec<u8>)> {
        let guard = self.inner.lock().expect("feature-flags lock poisoned");
        let generation = guard.snapshot_generation;
        let bytes = self.toml_bytes()?;
        Ok((generation, bytes))
    }

    /// Re-read the file into memory. Missing file = empty overrides
    /// (every flag is at its registry default). A parse error returns
    /// `Err` without touching the in-memory map — callers should log
    /// and continue rather than crashing the engine on a malformed
    /// file.
    ///
    /// Also loads and reconciles the sibling state-since sidecar: any flag
    /// whose effective value has not been recorded before (or differs from the
    /// last recorded value because of an offline file edit or registry default
    /// change) gets a lower-bound `exact: false` record at the current time.
    pub fn load(&self) -> Result<()> {
        let loaded_overrides = match std::fs::read_to_string(&self.path) {
            Ok(contents) => {
                let parsed: FileShape = toml::from_str(&contents)
                    .with_context(|| format!("parse feature flags file: {}", self.path.display()))?;
                parsed
                    .flags
                    .into_iter()
                    .filter(|(key, _)| self.catalog.flags.iter().any(|spec| spec.name == key))
                    .collect()
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("read feature flags file: {}", self.path.display()));
            }
        };

        let (loaded_since, loaded_experiments, sidecar_existed, can_write_sidecar) = match self.state_path() {
            Some(ref sp) => match std::fs::read_to_string(sp) {
                Ok(contents) => match toml::from_str::<StateFileShape>(&contents) {
                    Ok(parsed) => (parsed.flags, parsed.experiments, true, true),
                    // A corrupt sidecar must never break flag overrides; rewrite it
                    // with lower-bound records so subsequent loads see valid TOML.
                    Err(err) => {
                        eprintln!(
                            "warning: could not parse feature flag duration metadata {}: {err}",
                            sp.display()
                        );
                        (BTreeMap::new(), BTreeMap::new(), false, true)
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    (BTreeMap::new(), BTreeMap::new(), false, true)
                }
                // Preserve the on-disk sidecar on non-NotFound read errors (e.g. EACCES, EIO)
                // so transient I/O failures do not overwrite exact timestamps with lower bounds.
                Err(err) => {
                    eprintln!(
                        "warning: could not read feature flag duration metadata {}: {err}",
                        sp.display()
                    );
                    (BTreeMap::new(), BTreeMap::new(), false, false)
                }
            },
            None => (BTreeMap::new(), BTreeMap::new(), false, false),
        };

        let now = self.now_epoch_secs();
        let mut reconciled = HashMap::with_capacity(self.catalog.flags.len());
        let mut changed = !sidecar_existed
            || loaded_since
                .keys()
                .any(|key| !self.catalog.flags.iter().any(|spec| spec.name == key))
            || loaded_experiments
                .keys()
                .any(|key| !self.experiments.iter().any(|spec| spec.key == key));
        for spec in &self.catalog.flags {
            let effective = loaded_overrides.get(spec.name).copied().unwrap_or(spec.default_enabled);
            let record = match loaded_since.get(spec.name).copied() {
                Some(existing) if existing.enabled == effective => existing,
                _ => {
                    changed = true;
                    FlagStateRecord {
                        enabled: effective,
                        since_epoch_secs: now,
                        exact: false,
                    }
                }
            };
            reconciled.insert(spec.name.to_owned(), record);
        }

        let effective_experiments = self.effective_experiment_states(&loaded_overrides);
        let mut reconciled_experiments = HashMap::with_capacity(self.experiments.len());
        for spec in &self.experiments {
            let effective = effective_experiments[spec.key];
            let record = match loaded_experiments.get(spec.key).copied() {
                Some(existing) if existing.state == effective => existing,
                None => {
                    changed = true;
                    self.seed_experiment_history(spec, effective, &reconciled, now)
                }
                Some(_) => {
                    changed = true;
                    ExperimentStateRecord {
                        state: effective,
                        since_epoch_secs: now,
                        exact: false,
                    }
                }
            };
            reconciled_experiments.insert(spec.key.to_owned(), record);
        }

        {
            let mut inner = self.inner.lock().expect("feature-flags lock poisoned");
            inner.overrides = loaded_overrides;
            inner.state_since = reconciled.clone();
            inner.experiment_state_since = reconciled_experiments.clone();
            bump_snapshot_generation(&mut inner.snapshot_generation);
            self.notify_watchers(&inner);
        }

        if can_write_sidecar
            && changed
            && let Some(sp) = self.state_path()
            && sp
                .parent()
                .is_none_or(|parent| parent.as_os_str().is_empty() || parent.exists())
        {
            let _ = self.write_state_to_disk(&sp, &reconciled, &reconciled_experiments);
        }
        Ok(())
    }

    /// Resolve `name`'s current value. Returns the registry default
    /// when the flag has no on-disk override; returns `None` only when
    /// `name` doesn't match any registered flag.
    pub fn get(&self, name: &str) -> Option<bool> {
        let spec = self.catalog.flags.iter().find(|spec| spec.name == name)?;
        let inner = self.inner.lock().expect("feature-flags lock poisoned");
        Some(inner.overrides.get(name).copied().unwrap_or(spec.default_enabled))
    }

    /// Convenience for the consumer-side one-line check.
    /// Treats an unknown name as `false` — there is no caller-side
    /// "default true" for an unknown flag, since an unknown flag must
    /// be a typo on the consumer side that wasn't caught by review.
    pub fn is_enabled(&self, flag: impl FlagQuery) -> bool {
        self.get(flag.name()).unwrap_or(false)
    }

    /// Read `name` from the override file without loading or writing the
    /// state-since sidecar. Missing, unreadable, or unparseable files fall
    /// back to the registry default. Unknown names are `false`.
    pub fn peek_enabled(&self, name: &str) -> bool {
        let Some(spec) = self.catalog.flags.iter().find(|spec| spec.name == name) else {
            return false;
        };
        match std::fs::read_to_string(&self.path) {
            Ok(contents) => toml::from_str::<FileShape>(&contents)
                .ok()
                .and_then(|parsed| parsed.flags.get(name).copied())
                .unwrap_or(spec.default_enabled),
            Err(_) => spec.default_enabled,
        }
    }

    /// Read a flag and its change generation together. Successful value changes
    /// remain observable even when a flag is toggled twice between reads.
    pub fn value_and_generation(&self, name: &str) -> (bool, u64) {
        let inner = self.inner.lock().expect("feature-flags lock poisoned");
        let default = self
            .catalog
            .flags
            .iter()
            .find(|spec| spec.name == name)
            .is_some_and(|spec| spec.default_enabled);
        (
            inner.overrides.get(name).copied().unwrap_or(default),
            inner.generations.get(name).copied().unwrap_or(0),
        )
    }

    /// Whether just-in-time conflict resolution is on right now, from the
    /// live value of the deferral flag.
    pub fn conflict_deferral_arm(&self) -> ConflictDeferralArm {
        ConflictDeferralArm::assign(self.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_FLAG))
    }

    /// Override `name` to `enabled` and atomically persist the new
    /// state to disk. Returns `Err` if `name` is not a registered
    /// flag (the debug pane sends only registered names, so this is
    /// effectively a programming-error path). If persistence fails,
    /// the in-memory map is left unchanged so memory and disk stay in
    /// sync.
    pub fn set(&self, name: &str, enabled: bool) -> Result<()> {
        self.set_values(&[(name, enabled)])
    }

    /// Set the existing experiment flags in one persisted update. Lane and
    /// prerequisite evaluation remains in `experiment_state`.
    pub fn set_experiment_state(&self, name: &str, state: &str) -> Result<()> {
        let spec = self
            .experiments
            .iter()
            .find(|spec| spec.key == name)
            .copied()
            .ok_or_else(|| {
                if is_retired_experiment(name) {
                    anyhow::anyhow!(
                        "Experiment {name} is not active. Closed experiments need a new version before restarting."
                    )
                } else {
                    anyhow::anyhow!("{name} is not an experiment.")
                }
            })?;
        let (enabled, split) = match state {
            "off" => return self.set_values(&[(name, false)]),
            "split" if spec.splits => (true, true),
            "all" => (true, false),
            _ => anyhow::bail!("Choose Off, A/B, or On; A/B requires an experiment with a split flag."),
        };
        if spec.splits {
            self.set_values(&[(name, enabled), (&format!("{name}_ab_split"), split)])
        } else {
            self.set_values(&[(name, enabled)])
        }
    }

    fn set_values(&self, values: &[(&str, bool)]) -> Result<()> {
        for (name, _) in values {
            if !self.catalog.flags.iter().any(|spec| spec.name == *name) {
                anyhow::bail!("unknown feature flag: {name}");
            }
        }
        let mut inner = self.inner.lock().expect("feature-flags lock poisoned");
        let mut proposed = inner.overrides.clone();
        let mut proposed_since = inner.state_since.clone();
        let now = self.now_epoch_secs();
        let mut since_changed = false;
        for (name, enabled) in values {
            let default = self
                .catalog
                .flags
                .iter()
                .find(|spec| spec.name == *name)
                .is_some_and(|spec| spec.default_enabled);
            let before_effective = inner.overrides.get(*name).copied().unwrap_or(default);
            proposed.insert((*name).to_owned(), *enabled);
            if before_effective != *enabled {
                proposed_since.insert(
                    (*name).to_owned(),
                    FlagStateRecord {
                        enabled: *enabled,
                        since_epoch_secs: now,
                        exact: true,
                    },
                );
                since_changed = true;
            } else if !proposed_since.contains_key(*name) {
                proposed_since.insert(
                    (*name).to_owned(),
                    FlagStateRecord {
                        enabled: *enabled,
                        since_epoch_secs: now,
                        exact: false,
                    },
                );
                since_changed = true;
            }
        }
        let mut proposed_exp_since = inner.experiment_state_since.clone();
        since_changed |=
            self.reconcile_experiment_transitions(&inner.overrides, &proposed, now, &mut proposed_exp_since);
        self.write_map_to_disk(&proposed)?;
        if since_changed && let Some(sp) = self.state_path() {
            self.persist_state_best_effort(&sp, &proposed_since, &proposed_exp_since);
        }
        for (name, enabled) in values {
            let default = self
                .catalog
                .flags
                .iter()
                .find(|spec| spec.name == *name)
                .is_some_and(|spec| spec.default_enabled);
            if inner.overrides.get(*name).copied().unwrap_or(default) != *enabled {
                *inner.generations.entry((*name).to_owned()).or_default() += 1;
            }
        }
        inner.overrides = proposed;
        inner.state_since = proposed_since;
        inner.experiment_state_since = proposed_exp_since;
        bump_snapshot_generation(&mut inner.snapshot_generation);
        self.notify_watchers(&inner);
        Ok(())
    }

    /// Drop the explicit override on `name` so it reads its registry default
    /// again, and atomically persist the result. Returns `Ok(false)` when the
    /// flag had no override (nothing is rewritten) and `Err` when `name` is
    /// not a registered flag. If persistence fails, the in-memory override is
    /// preserved so a retry after fixing the filesystem still persists the
    /// removal.
    pub fn unset(&self, name: &str) -> Result<bool> {
        if !self.catalog.flags.iter().any(|spec| spec.name == name) {
            anyhow::bail!("unknown feature flag: {name}");
        }
        let mut inner = self.inner.lock().expect("feature-flags lock poisoned");
        if !inner.overrides.contains_key(name) {
            return Ok(false);
        }
        let mut proposed = inner.overrides.clone();
        proposed.remove(name);
        let default = self
            .catalog
            .flags
            .iter()
            .find(|spec| spec.name == name)
            .is_some_and(|spec| spec.default_enabled);
        let effective_changed = inner.overrides.get(name).copied() != Some(default);
        let now = self.now_epoch_secs();
        let mut proposed_since = inner.state_since.clone();
        let mut proposed_exp_since = inner.experiment_state_since.clone();
        if effective_changed {
            proposed_since.insert(
                name.to_owned(),
                FlagStateRecord {
                    enabled: default,
                    since_epoch_secs: now,
                    exact: true,
                },
            );
            self.reconcile_experiment_transitions(&inner.overrides, &proposed, now, &mut proposed_exp_since);
        }
        self.write_map_to_disk(&proposed)?;
        if effective_changed && let Some(sp) = self.state_path() {
            self.persist_state_best_effort(&sp, &proposed_since, &proposed_exp_since);
        }
        if effective_changed {
            *inner.generations.entry(name.to_owned()).or_default() += 1;
        }
        inner.overrides = proposed;
        inner.state_since = proposed_since;
        inner.experiment_state_since = proposed_exp_since;
        bump_snapshot_generation(&mut inner.snapshot_generation);
        self.notify_watchers(&inner);
        Ok(true)
    }

    /// Whether `name` has an explicit override (as opposed to reading its
    /// registry default). `None` when `name` is not a registered flag.
    pub fn is_overridden(&self, name: &str) -> Option<bool> {
        self.catalog.flags.iter().find(|spec| spec.name == name)?;
        let inner = self.inner.lock().expect("feature-flags lock poisoned");
        Some(inner.overrides.contains_key(name))
    }

    /// Kill switches eligible for automatic removal at `now_epoch_s`: a typed
    /// `KillSwitch` from the joined declarations or a legacy switch listed in
    /// [`CLASSIFIED_LEGACY_KILL_SWITCHES`], currently `on`, and continuously
    /// `on` for at least seven days according to the recorded state timestamp.
    ///
    /// `off` switches, lasting options, experiments, route trials, First
    /// Cleanup switches and unclassified legacy flags are never returned.
    pub fn expired_kill_switches(&self, now_epoch_s: i64) -> Vec<ExpiredKillSwitch> {
        let inner = self.inner.lock().expect("feature-flags lock poisoned");
        let mut expired = Vec::new();
        for spec in &self.catalog.flags {
            let typed = self.catalog.typed_kill_switches.contains(spec.name);
            let legacy = is_classified_legacy_kill_switch(spec.name);
            if !(typed || legacy) || is_protected_non_kill_switch(spec.name) || is_first_cleanup_flag(spec.name) {
                continue;
            }
            let enabled = inner.overrides.get(spec.name).copied().unwrap_or(spec.default_enabled);
            if !enabled {
                continue;
            }
            let Some(record) = inner.state_since.get(spec.name) else {
                continue;
            };
            if !record.enabled || now_epoch_s.saturating_sub(record.since_epoch_secs) < KILL_SWITCH_EXPIRY_SECS {
                continue;
            }
            expired.push(ExpiredKillSwitch {
                name: spec.name.to_owned(),
                state_since_epoch_s: record.since_epoch_secs,
                state_since_exact: record.exact,
            });
        }
        expired.sort_by(|a, b| a.name.cmp(&b.name));
        expired
    }

    /// Current snapshot of every registered flag, sorted case-insensitively
    /// by name within each category. Categories retain their first-seen
    /// order in [`REGISTRY`]. Used by the app and bossctl list RPC.
    ///
    /// `capabilities` is the live [`CapabilityRegistry`] to consult
    /// when populating `capability_present` on each snapshot. Pass
    /// `None` in tests or callers that don't have a registry handy —
    /// any flag with a `capability_id` will report
    /// `capability_present: Some(false)` in that case.
    pub fn snapshot_all(&self, capabilities: Option<&CapabilityRegistry>) -> Vec<FeatureFlagSnapshot> {
        self.snapshot_registry(&self.catalog.flags.clone(), capabilities)
    }

    pub(crate) fn snapshot_registry(
        &self,
        registry: &[FeatureFlagSpec],
        capabilities: Option<&CapabilityRegistry>,
    ) -> Vec<FeatureFlagSnapshot> {
        let mut categories = HashMap::new();
        for spec in registry {
            let next = categories.len();
            categories.entry(spec.category).or_insert(next);
        }
        let mut specs: Vec<_> = registry.iter().collect();
        specs.sort_by_cached_key(|spec| (categories[spec.category], spec.name.to_lowercase()));
        let mut inner = self.inner.lock().expect("feature-flags lock poisoned");
        let now = self.now_epoch_secs();
        specs
            .into_iter()
            .map(|spec| {
                let enabled = inner.overrides.get(spec.name).copied().unwrap_or(spec.default_enabled);
                let overridden = inner.overrides.contains_key(spec.name);
                let capability_present = spec
                    .capability_id
                    .map(|cap_id| capabilities.is_some_and(|reg| reg.is_present(cap_id)));
                let record = match inner.state_since.get(spec.name).copied() {
                    Some(existing) if existing.enabled == enabled => existing,
                    _ => {
                        let fallback = FlagStateRecord {
                            enabled,
                            since_epoch_secs: now,
                            exact: false,
                        };
                        inner.state_since.insert(spec.name.to_owned(), fallback);
                        fallback
                    }
                };
                FeatureFlagSnapshot {
                    name: spec.name.to_owned(),
                    description: spec.description.to_owned(),
                    category: spec.category.to_owned(),
                    default_enabled: spec.default_enabled,
                    enabled,
                    capability_present,
                    overridden,
                    state_since_epoch_s: Some(record.since_epoch_secs),
                    state_since_exact: record.exact,
                }
            })
            .collect()
    }

    fn effective_experiment_states(
        &self,
        overrides: &HashMap<String, bool>,
    ) -> HashMap<String, PersistedExperimentState> {
        let flag = |name: &str| {
            let default = self
                .catalog
                .flags
                .iter()
                .find(|spec| spec.name == name)
                .is_some_and(|spec| spec.default_enabled);
            overrides.get(name).copied().unwrap_or(default)
        };
        self.experiments
            .iter()
            .map(|spec| {
                (
                    spec.key.to_owned(),
                    PersistedExperimentState::from(experiment_state(&self.experiments, spec.key, &flag)),
                )
            })
            .collect()
    }

    fn reconcile_experiment_transitions(
        &self,
        before_overrides: &HashMap<String, bool>,
        after_overrides: &HashMap<String, bool>,
        now: i64,
        proposed: &mut HashMap<String, ExperimentStateRecord>,
    ) -> bool {
        let before = self.effective_experiment_states(before_overrides);
        let after = self.effective_experiment_states(after_overrides);
        let mut changed = false;
        for spec in &self.experiments {
            let prev = before[spec.key];
            let next = after[spec.key];
            if prev != next {
                proposed.insert(
                    spec.key.to_owned(),
                    ExperimentStateRecord {
                        state: next,
                        since_epoch_secs: now,
                        exact: true,
                    },
                );
                changed = true;
            } else if !proposed.contains_key(spec.key) {
                proposed.insert(
                    spec.key.to_owned(),
                    ExperimentStateRecord {
                        state: next,
                        since_epoch_secs: now,
                        exact: false,
                    },
                );
                changed = true;
            }
        }
        changed
    }

    fn write_map_to_disk(&self, flags: &HashMap<String, bool>) -> Result<()> {
        let shape = FileShape { flags: flags.clone() };
        let serialized = toml::to_string_pretty(&shape).context("serialize feature flags to TOML")?;
        Self::write_atomic_toml(&self.path, &serialized, "feature-flags")
    }

    fn persist_state_best_effort(
        &self,
        path: &Path,
        state_since: &HashMap<String, FlagStateRecord>,
        experiment_state_since: &HashMap<String, ExperimentStateRecord>,
    ) {
        if let Err(err) = self.write_state_to_disk(path, state_since, experiment_state_since) {
            eprintln!("warning: could not persist feature flag duration metadata: {err:#}");
            // An old exact record could match again after two failed writes
            // toggle a flag back. Discard it so reload uses lower bounds.
            if let Err(err) = std::fs::remove_file(path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!(
                    "warning: could not remove stale feature flag duration metadata {}: {err}",
                    path.display()
                );
            }
        }
    }

    fn write_state_to_disk(
        &self,
        path: &Path,
        state_since: &HashMap<String, FlagStateRecord>,
        experiment_state_since: &HashMap<String, ExperimentStateRecord>,
    ) -> Result<()> {
        let shape = StateFileShape {
            flags: state_since.iter().map(|(key, record)| (key.clone(), *record)).collect(),
            experiments: experiment_state_since
                .iter()
                .map(|(key, record)| (key.clone(), *record))
                .collect(),
        };
        let serialized = toml::to_string_pretty(&shape).context("serialize feature flags state to TOML")?;
        Self::write_atomic_toml(path, &serialized, "feature-flags state")
    }

    fn write_atomic_toml(path: &Path, serialized: &str, label: &str) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {label} parent dir: {}", parent.display()))?;
        }

        // Temp-then-rename: a concurrent reader either sees the old
        // file or the new one, never a half-written file. Linux/macOS
        // `rename` is atomic on the same filesystem; the temp file
        // lives next to the target so the rename never crosses a
        // device boundary.
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, serialized).with_context(|| format!("write {label} temp file: {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("rename {} → {}", tmp.display(), path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ordering_tests;
