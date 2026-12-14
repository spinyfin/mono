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
//! Two things — see `tools/boss/engine/feature-flags/README.md` for the
//! full procedure:
//!
//! 1. Add one new file, `src/flags/<name>.rs`, exporting `RANK` (debug-pane
//!    position) and `SPEC` (a [`FeatureFlagSpec`]: name, description,
//!    category, default). The build collects every file in `src/flags/`
//!    into [`REGISTRY`]; no shared file is edited.
//! 2. In the consumer site, call `feature_flags.is_enabled("name")` —
//!    one line.
//!
//! Defaults: ON unless the flag is known-risky. The flag store hides
//! the default's source from callers — they get a `bool` either way.
//! Experiment flags (category `experiments`) are the deliberate exception:
//! they ship off and are registered in their own entry files — see the README.
//! Route trials use the same category and also ship off; they occupy the
//! `Routing` lane and compile their share into the key.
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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

mod experiment_key;
pub use experiment_key::{ExperimentKey, KnownExperimentKey, RetiredExperimentKey, UnknownExperimentKey};
mod experiments;
pub use experiments::{
    ApplicableDrivers, BATCHED_SEARCH_EXPERIMENT, EXPERIMENT_FLAG_CATEGORY, EXPERIMENTS, ExperimentArm,
    ExperimentArmSet, ExperimentFocus, ExperimentLane, ExperimentListState, ExperimentListing, ExperimentPrimaryMetric,
    ExperimentRunPredicate, ExperimentSpec, ExperimentState, GuardrailSample, QualificationSource, RETIRED_EXPERIMENTS,
    RetiredExperiment, RetiredExperimentOutcome, TREATMENT_BUCKET_LIMIT, WORKER_AUTOCOMPACT_EXPERIMENT,
    ab_split_flag_name, assign_arm, experiment_applicable_drivers, experiment_reporting_focus,
    experiment_run_predicate, experiment_spec, experiment_state, experiment_version, is_retired_experiment,
    is_valid_key, list_experiments, primary_metric_for_stage, resolve_arms, resolve_arms_for_driver,
    resolve_coordinator_arms, retired_experiment,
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

/// Which arm of the just-in-time conflict-resolution rollout a PR is in.
///
/// The arm is a pure function of the two deferral flags and the PR number,
/// so every detection pass assigns the same PR to the same arm for as long
/// as the flags stay put. It is also written onto each `conflict_resolutions`
/// row at detection time, because the flags can change mid-experiment and
/// the analysis must compare what was actually done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictDeferralArm {
    /// Deferral is off: every conflict is resolved on detection and no
    /// experiment is running.
    Off,
    /// Experiment control arm: resolved on detection, exactly as with
    /// deferral off, but labelled so it can be compared with the treatment.
    Control,
    /// Treatment: the conflict is recorded and resolved only once the PR is
    /// otherwise ready to merge or a human asks.
    Deferred,
}

impl ConflictDeferralArm {
    /// Assign an arm from the two flag values and the PR number.
    ///
    /// With the A/B split on, odd-numbered PRs are the treatment arm and
    /// even-numbered PRs the control arm. A PR whose number is unknown is
    /// put in the control arm: resolving on detection is the established
    /// behaviour, so it is the safe side for a row the experiment cannot
    /// classify.
    pub fn assign(deferral_enabled: bool, ab_split_enabled: bool, pr_number: Option<u64>) -> Self {
        if !deferral_enabled {
            return Self::Off;
        }
        if !ab_split_enabled {
            return Self::Deferred;
        }
        match pr_number {
            Some(number) if number % 2 == 1 => Self::Deferred,
            _ => Self::Control,
        }
    }

    /// Whether a conflict in this arm waits for the PR to be ready.
    pub fn defers(self) -> bool {
        matches!(self, Self::Deferred)
    }

    /// Stable value for the ledger's `deferral_arm` column. `None` while no
    /// rollout is running, so rows written with deferral off stay unlabelled.
    pub fn ledger_label(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Control => Some("control"),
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

/// Thread-safe store. Holds an in-memory map of overrides keyed by
/// flag name; falls back to the registry default for any flag not in
/// the map. Backed by a TOML file the engine reads at boot and
/// rewrites on every `set`.
#[derive(Debug)]
pub struct FeatureFlagsStore {
    path: PathBuf,
    state: Mutex<HashMap<String, bool>>,
    generations: Mutex<HashMap<String, u64>>,
    flags: Vec<FeatureFlagSpec>,
    experiments: Vec<ExperimentSpec>,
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
            state: Mutex::new(HashMap::new()),
            generations: Mutex::new(HashMap::new()),
            flags,
            experiments,
        }
    }

    /// A store at `path` that uses this store's registries.
    pub fn with_path(&self, path: PathBuf) -> Self {
        Self::with_registries(path, self.flags.clone(), self.experiments.clone())
    }

    /// Flag specs this store resolves against.
    pub fn flag_specs(&self) -> &[FeatureFlagSpec] {
        &self.flags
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

    /// Path the store reads/writes. Test-only callers can inspect it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-read the file into memory. Missing file = empty overrides
    /// (every flag is at its registry default). A parse error returns
    /// `Err` without touching the in-memory map — callers should log
    /// and continue rather than crashing the engine on a malformed
    /// file.
    pub fn load(&self) -> Result<()> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut guard = self.state.lock().expect("feature-flags lock poisoned");
                guard.clear();
                return Ok(());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read feature flags file: {}", self.path.display()));
            }
        };
        let parsed: FileShape =
            toml::from_str(&contents).with_context(|| format!("parse feature flags file: {}", self.path.display()))?;
        let mut guard = self.state.lock().expect("feature-flags lock poisoned");
        guard.clear();
        for (key, value) in parsed.flags {
            // Drop entries that don't match any registry name. Keeps
            // the in-memory map tidy and avoids hanging onto state for
            // a flag that has been removed from the codebase.
            if self.flags.iter().any(|spec| spec.name == key) {
                guard.insert(key, value);
            }
        }
        Ok(())
    }

    /// Resolve `name`'s current value. Returns the registry default
    /// when the flag has no on-disk override; returns `None` only when
    /// `name` doesn't match any registered flag.
    pub fn get(&self, name: &str) -> Option<bool> {
        let spec = self.flags.iter().find(|spec| spec.name == name)?;
        let guard = self.state.lock().expect("feature-flags lock poisoned");
        Some(guard.get(name).copied().unwrap_or(spec.default_enabled))
    }

    /// Convenience for the consumer-side one-line check.
    /// Treats an unknown name as `false` — there is no caller-side
    /// "default true" for an unknown flag, since an unknown flag must
    /// be a typo on the consumer side that wasn't caught by review.
    pub fn is_enabled(&self, name: &str) -> bool {
        self.get(name).unwrap_or(false)
    }

    /// Read a flag and its change generation together. Successful value changes
    /// remain observable even when a flag is toggled twice between reads.
    pub fn value_and_generation(&self, name: &str) -> (bool, u64) {
        let state = self.state.lock().expect("feature-flags lock poisoned");
        let generations = self
            .generations
            .lock()
            .expect("feature-flags generations lock poisoned");
        let default = self
            .flags
            .iter()
            .find(|spec| spec.name == name)
            .is_some_and(|spec| spec.default_enabled);
        (
            state.get(name).copied().unwrap_or(default),
            generations.get(name).copied().unwrap_or(0),
        )
    }

    /// The just-in-time conflict-resolution arm `pr_number` is in right
    /// now, from the live values of the two deferral flags.
    pub fn conflict_deferral_arm(&self, pr_number: Option<u64>) -> ConflictDeferralArm {
        ConflictDeferralArm::assign(
            self.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_FLAG),
            self.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG),
            pr_number,
        )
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
            if !self.flags.iter().any(|spec| spec.name == *name) {
                anyhow::bail!("unknown feature flag: {name}");
            }
        }
        let mut guard = self.state.lock().expect("feature-flags lock poisoned");
        let mut proposed = guard.clone();
        for (name, enabled) in values {
            proposed.insert((*name).to_owned(), *enabled);
        }
        self.write_map_to_disk(&proposed)?;
        let mut generations = self
            .generations
            .lock()
            .expect("feature-flags generations lock poisoned");
        for (name, enabled) in values {
            let default = self
                .flags
                .iter()
                .find(|spec| spec.name == *name)
                .is_some_and(|spec| spec.default_enabled);
            if guard.get(*name).copied().unwrap_or(default) != *enabled {
                *generations.entry((*name).to_owned()).or_default() += 1;
            }
        }
        *guard = proposed;
        Ok(())
    }

    /// Drop the explicit override on `name` so it reads its registry default
    /// again, and atomically persist the result. Returns `Ok(false)` when the
    /// flag had no override (nothing is rewritten) and `Err` when `name` is
    /// not a registered flag. If persistence fails, the in-memory override is
    /// preserved so a retry after fixing the filesystem still persists the
    /// removal.
    pub fn unset(&self, name: &str) -> Result<bool> {
        if !self.flags.iter().any(|spec| spec.name == name) {
            anyhow::bail!("unknown feature flag: {name}");
        }
        let mut guard = self.state.lock().expect("feature-flags lock poisoned");
        if !guard.contains_key(name) {
            return Ok(false);
        }
        let mut proposed = guard.clone();
        proposed.remove(name);
        self.write_map_to_disk(&proposed)?;
        let default = self
            .flags
            .iter()
            .find(|spec| spec.name == name)
            .is_some_and(|spec| spec.default_enabled);
        if guard.get(name).copied() != Some(default) {
            let mut generations = self
                .generations
                .lock()
                .expect("feature-flags generations lock poisoned");
            *generations.entry(name.to_owned()).or_default() += 1;
        }
        *guard = proposed;
        Ok(true)
    }

    /// Whether `name` has an explicit override (as opposed to reading its
    /// registry default). `None` when `name` is not a registered flag.
    pub fn is_overridden(&self, name: &str) -> Option<bool> {
        self.flags.iter().find(|spec| spec.name == name)?;
        let guard = self.state.lock().expect("feature-flags lock poisoned");
        Some(guard.contains_key(name))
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
        self.snapshot_registry(&self.flags.clone(), capabilities)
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
        let guard = self.state.lock().expect("feature-flags lock poisoned");
        specs
            .into_iter()
            .map(|spec| {
                let enabled = guard.get(spec.name).copied().unwrap_or(spec.default_enabled);
                let capability_present = spec
                    .capability_id
                    .map(|cap_id| capabilities.is_some_and(|reg| reg.is_present(cap_id)));
                FeatureFlagSnapshot {
                    name: spec.name.to_owned(),
                    description: spec.description.to_owned(),
                    category: spec.category.to_owned(),
                    default_enabled: spec.default_enabled,
                    enabled,
                    capability_present,
                    overridden: guard.contains_key(spec.name),
                }
            })
            .collect()
    }

    fn write_map_to_disk(&self, flags: &HashMap<String, bool>) -> Result<()> {
        let shape = FileShape { flags: flags.clone() };
        let serialized = toml::to_string_pretty(&shape).context("serialize feature flags to TOML")?;

        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create feature-flags parent dir: {}", parent.display()))?;
        }

        // Temp-then-rename: a concurrent reader either sees the old
        // file or the new one, never a half-written file. Linux/macOS
        // `rename` is atomic on the same filesystem; the temp file
        // lives next to the target so the rename never crosses a
        // device boundary.
        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, serialized)
            .with_context(|| format!("write feature-flags temp file: {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("rename {} → {}", tmp.display(), self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ordering_tests;
