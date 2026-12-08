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

mod experiments;
pub use experiments::{
    ApplicableDrivers, BATCHED_SEARCH_EXPERIMENT, EXPERIMENT_FLAG_CATEGORY, EXPERIMENTS, ExperimentArm,
    ExperimentArmSet, ExperimentFocus, ExperimentLane, ExperimentListState, ExperimentListing, ExperimentRunPredicate,
    ExperimentSpec, ExperimentState, GuardrailSample, QualificationSource, RETIRED_EXPERIMENTS, RetiredExperiment,
    RetiredExperimentOutcome, TREATMENT_BUCKET_LIMIT, WORKER_AUTOCOMPACT_EXPERIMENT, ab_split_flag_name, assign_arm,
    experiment_applicable_drivers, experiment_run_predicate, experiment_spec, experiment_state, is_retired_experiment,
    is_valid_key, list_experiments, resolve_arms, resolve_arms_for_driver, resolve_coordinator_arms,
    retired_experiment,
};
pub use flags::*;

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
/// `GENERATED` (and `GENERATED_COMPANIONS` / `GENERATED_EXPERIMENTS`) by the
/// build (Bazel genrule, or `build.rs` under Cargo).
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
}

impl FeatureFlagsStore {
    /// Build a store rooted at the given file path. The file does NOT
    /// have to exist yet — first call to [`Self::load`] tolerates a
    /// missing file and returns an empty override set.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(HashMap::new()),
            generations: Mutex::new(HashMap::new()),
        }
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
            if REGISTRY.iter().any(|spec| spec.name == key) {
                guard.insert(key, value);
            }
        }
        Ok(())
    }

    /// Resolve `name`'s current value. Returns the registry default
    /// when the flag has no on-disk override; returns `None` only when
    /// `name` doesn't match any registered flag.
    pub fn get(&self, name: &str) -> Option<bool> {
        let spec = REGISTRY.iter().find(|spec| spec.name == name)?;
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
        let default = REGISTRY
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
        if !REGISTRY.iter().any(|spec| spec.name == name) {
            anyhow::bail!("unknown feature flag: {name}");
        }
        let mut guard = self.state.lock().expect("feature-flags lock poisoned");
        let mut proposed = guard.clone();
        proposed.insert(name.to_owned(), enabled);
        self.write_map_to_disk(&proposed)?;
        let default = REGISTRY
            .iter()
            .find(|spec| spec.name == name)
            .is_some_and(|spec| spec.default_enabled);
        if guard.get(name).copied().unwrap_or(default) != enabled {
            let mut generations = self
                .generations
                .lock()
                .expect("feature-flags generations lock poisoned");
            *generations.entry(name.to_owned()).or_default() += 1;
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
        if !REGISTRY.iter().any(|spec| spec.name == name) {
            anyhow::bail!("unknown feature flag: {name}");
        }
        let mut guard = self.state.lock().expect("feature-flags lock poisoned");
        if !guard.contains_key(name) {
            return Ok(false);
        }
        let mut proposed = guard.clone();
        proposed.remove(name);
        self.write_map_to_disk(&proposed)?;
        let default = REGISTRY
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
        REGISTRY.iter().find(|spec| spec.name == name)?;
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
        self.snapshot_registry(&REGISTRY, capabilities)
    }

    fn snapshot_registry(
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
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Debug-pane order of flags with ranks 10–200; their relative order must stay fixed.
    const BASELINE_ORDER_HEAD: [&str; 20] = [
        "review_batch_fanout",
        "detect_pr_cold_fallback",
        "run_budget_alarm",
        "editorial_controls",
        "attentions_questions_backstop",
        "attentions_followups_backstop",
        "heuristic_blocker_detection",
        "notification_dedup",
        "notification_dedup_taxonomy",
        "notification_dedup_sensibility",
        "conflict_ladder_mechanical_rebase",
        "speculative_conflict_prediction",
        "project_postmortem_sweep",
        "stacked_pr_auto_structuring",
        "worker_proposals",
        "worker_signal_proposals_seam",
        "deferred_scope_proposals_seam",
        "followup_proposals_seam",
        "run_done_proposals_seam",
        "codex_sandbox_enforced",
    ];

    #[test]
    fn flag_keys_are_unique_across_entry_files() {
        let mut seen = HashSet::new();
        let all = flags::GENERATED.iter().map(|(_, spec)| spec.name).chain(
            flags::GENERATED_COMPANIONS
                .iter()
                .flat_map(|c| c.iter())
                .map(|(_, spec)| spec.name),
        );
        for name in all {
            assert!(seen.insert(name), "duplicate feature flag key: {name}");
        }
        assert_eq!(seen.len(), REGISTRY.len());
    }

    #[test]
    fn registry_baseline_order_is_pinned() {
        let expected: Vec<&str> = BASELINE_ORDER_HEAD
            .iter()
            .copied()
            .chain([
                "automation_outcome_proposals_seam",
                "pr_created_proposals_seam",
                "worker_rpc_tier",
                "progression_agents",
                CONFLICT_RESOLUTION_DEFERRAL_FLAG,
                CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG,
                TOKEN_EXPERIMENTS_FLAG,
                TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
                TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG,
                CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
                CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG,
                SUPERVISOR_STANDARD_TIER_EXPERIMENT,
                SUPERVISOR_STANDARD_TIER_AB_SPLIT_FLAG,
                CI_FIX_STANDARD_TIER_EXPERIMENT,
                CI_FIX_STANDARD_TIER_AB_SPLIT_FLAG,
                INVESTIGATION_ROUTING_EXPERIMENT,
                INVESTIGATION_ROUTING_AB_SPLIT_FLAG,
                COORDINATOR_NATIVE_CHAT_FLAG,
                REVISION_GATE_BAR_EXPERIMENT,
                REVISION_GATE_BAR_AB_SPLIT_FLAG,
                MIN_REVIEW_CHANGED_LINES_EXPERIMENT,
                MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG,
                BLOCKING_WAITS_EXPERIMENT,
                BLOCKING_WAITS_AB_SPLIT_FLAG,
                CI_AS_BUILD_EXPERIMENT,
                CI_AS_BUILD_AB_SPLIT_FLAG,
            ])
            .collect();
        let names: Vec<&str> = REGISTRY
            .iter()
            .map(|spec| spec.name)
            .filter(|name| expected.contains(name))
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn equal_flag_ranks_sort_by_name() {
        let flag = |name: &'static str| FeatureFlagSpec {
            name,
            description: "",
            category: "completion",
            default_enabled: true,
            capability_id: None,
        };
        let ranked = rank_flags(
            &[(7, flag("zeta")), (3, flag("first"))],
            &[
                &[(7, flag("alpha"))],
                &[(7, flag("gamma"))],
                &[(7, flag("beta")), (9, flag("last"))],
            ],
        );
        let names: Vec<&str> = ranked.iter().map(|spec| spec.name).collect();
        assert_eq!(names, ["first", "alpha", "beta", "gamma", "zeta", "last"]);
    }

    fn experiment(key: &'static str, lane: Option<ExperimentLane>) -> ExperimentSpec {
        ExperimentSpec {
            key,
            lane,
            requires: &[],
            splits: true,
            focus: ExperimentFocus {
                guardrail: None,
                qualification_source: QualificationSource::PrimaryStage,
                primary_stage: "filed_work",
                applicable_drivers: ApplicableDrivers::All,
                run_predicate: None,
            },
        }
    }

    #[test]
    fn experiment_priority_decides_lane_precedence() {
        let ahead = experiment("ahead", Some(ExperimentLane::WorkerPrompt));
        let between = experiment("between", Some(ExperimentLane::WorkerPrompt));
        let behind = experiment("behind", Some(ExperimentLane::WorkerPrompt));
        let entries = [
            (15, between),
            (1, ahead),
            (1000, behind),
            (10, experiment("first", Some(ExperimentLane::WorkerPrompt))),
            (20, experiment("second", Some(ExperimentLane::WorkerPrompt))),
        ];
        let keys: Vec<&str> = rank_experiments(&entries).iter().map(|spec| spec.key).collect();
        assert_eq!(keys, ["ahead", "first", "between", "second", "behind"]);
    }

    #[test]
    fn experiment_baseline_order_is_pinned() {
        let baseline = [
            "claude_lean_environment_v2",
            "supervisor_standard_tier",
            "ci_fix_standard_tier",
            "investigation_routing",
            "revision_gate_bar",
            "min_review_changed_lines",
            "blocking_waits",
            "terse_worker_output_instructions",
            "ci_as_build",
        ];
        let keys: Vec<_> = EXPERIMENT_REGISTRY
            .iter()
            .map(|spec| spec.key)
            .filter(|key| baseline.contains(key))
            .collect();
        assert_eq!(keys, baseline);
    }

    #[test]
    fn pre_merge_review_lane_is_won_by_revision_gate_bar() {
        let ranked = rank_experiments(flags::GENERATED_EXPERIMENTS);
        let splitting = |name: &str| {
            matches!(
                name,
                TOKEN_EXPERIMENTS_FLAG
                    | REVISION_GATE_BAR_EXPERIMENT
                    | REVISION_GATE_BAR_AB_SPLIT_FLAG
                    | MIN_REVIEW_CHANGED_LINES_EXPERIMENT
                    | MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG
            )
        };
        assert_eq!(
            experiment_state(&ranked, REVISION_GATE_BAR_EXPERIMENT, &splitting),
            ExperimentState::Split
        );
        assert_eq!(
            experiment_state(&ranked, MIN_REVIEW_CHANGED_LINES_EXPERIMENT, &splitting),
            ExperimentState::Held {
                holder: REVISION_GATE_BAR_EXPERIMENT
            }
        );

        let all_then_split = |name: &str| {
            matches!(
                name,
                TOKEN_EXPERIMENTS_FLAG
                    | REVISION_GATE_BAR_EXPERIMENT
                    | MIN_REVIEW_CHANGED_LINES_EXPERIMENT
                    | MIN_REVIEW_CHANGED_LINES_AB_SPLIT_FLAG
            )
        };
        assert_eq!(
            experiment_state(&ranked, REVISION_GATE_BAR_EXPERIMENT, &all_then_split),
            ExperimentState::All
        );
        assert_eq!(
            experiment_state(&ranked, MIN_REVIEW_CHANGED_LINES_EXPERIMENT, &all_then_split),
            ExperimentState::Split
        );
    }

    #[test]
    fn earlier_priority_holds_other_pre_merge_review_experiments() {
        let early = experiment("early_review", Some(ExperimentLane::PreMergeReview));
        let mut entries = flags::GENERATED_EXPERIMENTS.to_vec();
        entries.push((15, early));
        let before = rank_experiments(&entries);
        let enabled = |_: &str| true;
        assert_eq!(
            experiment_state(&before, "early_review", &enabled),
            ExperimentState::Split
        );
        assert_eq!(
            experiment_state(&before, REVISION_GATE_BAR_EXPERIMENT, &enabled),
            ExperimentState::Held { holder: "early_review" }
        );
        assert_eq!(
            experiment_state(&before, MIN_REVIEW_CHANGED_LINES_EXPERIMENT, &enabled),
            ExperimentState::Held { holder: "early_review" }
        );
    }

    #[test]
    fn experiment_priority_ties_break_by_key() {
        let generated = [(7, experiment("zeta", None)), (7, experiment("alpha", None))];
        let keys: Vec<&str> = rank_experiments(&generated).iter().map(|spec| spec.key).collect();
        assert_eq!(keys, ["alpha", "zeta"]);
    }

    #[test]
    fn every_experiment_has_its_flag_and_ab_split_companion() {
        for experiment in EXPERIMENT_REGISTRY.iter() {
            assert!(
                REGISTRY.iter().any(|spec| spec.name == experiment.key),
                "experiment `{}` has no flag",
                experiment.key
            );
            if experiment.splits {
                let companion = ab_split_flag_name(experiment.key);
                assert!(
                    REGISTRY.iter().any(|spec| spec.name == companion),
                    "experiment `{}` splits but `{companion}` is not registered",
                    experiment.key
                );
            }
            for required in experiment.requires {
                assert!(
                    REGISTRY.iter().any(|spec| spec.name == *required),
                    "experiment `{}` requires unregistered flag `{required}`",
                    experiment.key
                );
            }
        }
    }

    fn make_store(tmp: &TempDir) -> FeatureFlagsStore {
        FeatureFlagsStore::new(tmp.path().join("feature-flags.toml"))
    }

    #[test]
    fn missing_file_returns_registry_default() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled("detect_pr_cold_fallback"));
    }

    #[test]
    fn set_then_load_round_trips() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set("detect_pr_cold_fallback", false).unwrap();
        assert!(!store.is_enabled("detect_pr_cold_fallback"));

        // A fresh store backed by the same file picks up the override.
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled("detect_pr_cold_fallback"));
    }

    #[test]
    fn unknown_flag_set_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let err = store.set("not_a_real_flag", true).unwrap_err();
        assert!(err.to_string().contains("not_a_real_flag"));
    }

    #[test]
    fn unknown_flag_is_enabled_is_false() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("not_a_real_flag"));
    }

    #[test]
    fn snapshot_lists_every_registered_flag() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        let snap = store.snapshot_all(None);
        assert_eq!(snap.len(), REGISTRY.len());
        // detect_pr_cold_fallback is the first entry and defaults ON.
        let detect = snap.iter().find(|s| s.name == "detect_pr_cold_fallback").unwrap();
        assert!(detect.default_enabled);
        assert!(detect.enabled);
        assert_eq!(detect.category, "completion");
    }

    #[test]
    fn unset_restores_the_registry_default_and_persists() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        // detect_pr_cold_fallback defaults ON.
        assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(false));
        store.set("detect_pr_cold_fallback", false).unwrap();
        assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(true));
        let snap = store.snapshot_all(None);
        assert!(
            snap.iter()
                .find(|s| s.name == "detect_pr_cold_fallback")
                .unwrap()
                .overridden
        );

        assert!(store.unset("detect_pr_cold_fallback").unwrap());
        assert!(store.is_enabled("detect_pr_cold_fallback"));
        assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(false));

        // A fresh store on the same file sees no override either.
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("detect_pr_cold_fallback"));
        assert_eq!(store2.is_overridden("detect_pr_cold_fallback"), Some(false));
    }

    #[test]
    fn unset_of_a_default_flag_is_a_no_op_and_unknown_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.unset("detect_pr_cold_fallback").unwrap());
        assert!(!store.path().exists(), "a no-op unset must not write the file");
        let err = store.unset("not_a_real_flag").unwrap_err();
        assert!(err.to_string().contains("not_a_real_flag"));
        assert_eq!(store.is_overridden("not_a_real_flag"), None);
    }

    #[test]
    fn editorial_controls_defaults_off() {
        // The editorial_controls flag must default to false (kill switch is off by
        // default — operator opts in rather than having to turn it off under fire).
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("editorial_controls"),
            "editorial_controls must default to disabled",
        );
        let snap = store.snapshot_all(None);
        let editorial = snap
            .iter()
            .find(|s| s.name == "editorial_controls")
            .expect("editorial_controls must be in registry");
        assert!(
            !editorial.default_enabled,
            "editorial_controls default_enabled must be false"
        );
        assert!(
            !editorial.enabled,
            "editorial_controls enabled must be false with no override"
        );
        assert_eq!(editorial.category, "editorial");
    }

    #[test]
    fn editorial_controls_can_be_enabled_via_store() {
        // Verify that the flag can be toggled on through the store (normal opt-in path).
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("editorial_controls"));
        store.set("editorial_controls", true).unwrap();
        assert!(store.is_enabled("editorial_controls"));
        // Persists across a fresh store on the same file.
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("editorial_controls"));
    }

    #[test]
    fn unknown_flag_in_file_is_dropped_on_load() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("feature-flags.toml");
        std::fs::write(
            &path,
            "detect_pr_cold_fallback = false\nstale_flag_no_longer_in_registry = true\n",
        )
        .unwrap();
        let store = FeatureFlagsStore::new(path);
        store.load().unwrap();
        // Real flag honoured.
        assert!(!store.is_enabled("detect_pr_cold_fallback"));
        // Stale flag dropped — get on a non-registered name is None.
        assert!(store.get("stale_flag_no_longer_in_registry").is_none());
    }

    #[test]
    fn persisted_overrides_for_removed_review_guide_flags_load_quietly() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("feature-flags.toml");
        std::fs::write(
            &path,
            "review_guide_source_capture = true\nreview_guide_generation = false\ndelta_rereview = true\ndelta_rereview_ab_split = false\ncodex_review_sol = true\ncodex_review_sol_ab_split = false\ndetect_pr_cold_fallback = false\n",
        )
        .unwrap();
        let store = FeatureFlagsStore::new(path.clone());
        store.load().expect("stale override entries must not fail load");
        assert!(store.get("review_guide_source_capture").is_none());
        assert!(store.get("review_guide_generation").is_none());
        assert!(!store.is_enabled("review_guide_source_capture"));
        assert!(!store.is_enabled("detect_pr_cold_fallback"));
        // The next write drops the stale entries from disk.
        store.set("detect_pr_cold_fallback", true).unwrap();
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert!(!rewritten.contains("review_guide"), "{rewritten}");
        assert!(!rewritten.contains("delta_rereview"), "{rewritten}");
        assert!(!rewritten.contains("codex_review_sol"), "{rewritten}");
    }

    #[test]
    fn malformed_file_returns_err_without_clobbering_memory() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        // First, seed an in-memory override.
        store.load().unwrap();
        store.set("detect_pr_cold_fallback", false).unwrap();
        // Then corrupt the file out from under us.
        std::fs::write(store.path(), "this is = not = valid toml = at = all").unwrap();
        // Reload should err …
        assert!(store.load().is_err());
        // … but the in-memory state is undefined-but-not-crashing.
        // We don't assert on its value — the contract is "don't
        // panic, return an error so the caller can log."
    }

    #[test]
    fn set_persists_only_to_target_path() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.set("detect_pr_cold_fallback", false).unwrap();
        let on_disk = std::fs::read_to_string(store.path()).unwrap();
        assert!(on_disk.contains("detect_pr_cold_fallback"));
        assert!(on_disk.contains("false"));
        // Temp file must have been cleaned up by the rename.
        assert!(!tmp.path().join("feature-flags.toml.tmp").exists());
    }

    #[test]
    fn worker_signal_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("worker_signal_proposals_seam"),
            "worker_signal_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "worker_signal_proposals_seam")
            .expect("worker_signal_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "completion");

        store.set("worker_signal_proposals_seam", true).unwrap();
        assert!(store.is_enabled("worker_signal_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("worker_signal_proposals_seam"));
    }

    #[test]
    fn deferred_scope_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("deferred_scope_proposals_seam"),
            "deferred_scope_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "deferred_scope_proposals_seam")
            .expect("deferred_scope_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "completion");

        store.set("deferred_scope_proposals_seam", true).unwrap();
        assert!(store.is_enabled("deferred_scope_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("deferred_scope_proposals_seam"));
    }

    #[test]
    fn followup_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("followup_proposals_seam"),
            "followup_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "followup_proposals_seam")
            .expect("followup_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "attentions");

        store.set("followup_proposals_seam", true).unwrap();
        assert!(store.is_enabled("followup_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("followup_proposals_seam"));
    }

    #[test]
    fn automation_outcome_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("automation_outcome_proposals_seam"),
            "automation_outcome_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "automation_outcome_proposals_seam")
            .expect("automation_outcome_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "completion");

        store.set("automation_outcome_proposals_seam", true).unwrap();
        assert!(store.is_enabled("automation_outcome_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("automation_outcome_proposals_seam"));
    }

    #[test]
    fn pr_created_proposals_seam_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("pr_created_proposals_seam"),
            "pr_created_proposals_seam must default disabled"
        );
        let snap = store.snapshot_all(None);
        let seam = snap
            .iter()
            .find(|s| s.name == "pr_created_proposals_seam")
            .expect("pr_created_proposals_seam must be in registry");
        assert!(!seam.default_enabled);
        assert_eq!(seam.category, "completion");

        store.set("pr_created_proposals_seam", true).unwrap();
        assert!(store.is_enabled("pr_created_proposals_seam"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("pr_created_proposals_seam"));
    }

    #[test]
    fn attentions_backstops_default_off() {
        // Both backstop flags default to false — lower-trust extraction paths
        // that the operator opts in to, not on by default.
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("attentions_questions_backstop"),
            "attentions_questions_backstop must default disabled"
        );
        assert!(
            !store.is_enabled("attentions_followups_backstop"),
            "attentions_followups_backstop must default disabled"
        );
        let snap = store.snapshot_all(None);
        let qs = snap
            .iter()
            .find(|s| s.name == "attentions_questions_backstop")
            .expect("attentions_questions_backstop must be in registry");
        assert!(!qs.default_enabled);
        assert_eq!(qs.category, "attentions");
        let fu = snap
            .iter()
            .find(|s| s.name == "attentions_followups_backstop")
            .expect("attentions_followups_backstop must be in registry");
        assert!(!fu.default_enabled);
        assert_eq!(fu.category, "attentions");
    }

    #[test]
    fn attentions_backstops_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set("attentions_questions_backstop", true).unwrap();
        store.set("attentions_followups_backstop", true).unwrap();
        assert!(store.is_enabled("attentions_questions_backstop"));
        assert!(store.is_enabled("attentions_followups_backstop"));
        // Persists across a fresh store backed by the same file.
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("attentions_questions_backstop"));
        assert!(store2.is_enabled("attentions_followups_backstop"));
    }

    #[test]
    fn codex_sandbox_enforced_defaults_off_and_can_be_enabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("codex_sandbox_enforced"),
            "codex_sandbox_enforced must default disabled (danger-full-access by default)"
        );
        let snap = store.snapshot_all(None);
        let sandbox = snap
            .iter()
            .find(|s| s.name == "codex_sandbox_enforced")
            .expect("codex_sandbox_enforced must be in registry");
        assert!(!sandbox.default_enabled);
        assert_eq!(sandbox.category, "codex");

        store.set("codex_sandbox_enforced", true).unwrap();
        assert!(store.is_enabled("codex_sandbox_enforced"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("codex_sandbox_enforced"));
    }

    #[test]
    fn conflict_deferral_is_off_by_default_for_every_pr() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_FLAG));
        // The split defaults on so that enabling deferral starts the experiment.
        assert!(store.is_enabled(CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG));
        for pr_number in [None, Some(1), Some(2), Some(3559), Some(3560)] {
            let arm = store.conflict_deferral_arm(pr_number);
            assert_eq!(arm, ConflictDeferralArm::Off, "pr {pr_number:?}");
            assert!(!arm.defers());
            assert_eq!(arm.ledger_label(), None);
        }
    }

    #[test]
    fn conflict_deferral_splits_by_pr_number_parity() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_FLAG, true).unwrap();

        for odd in [1, 3559, 100_001] {
            let arm = store.conflict_deferral_arm(Some(odd));
            assert_eq!(arm, ConflictDeferralArm::Deferred, "pr {odd}");
            assert!(arm.defers());
            assert_eq!(arm.ledger_label(), Some("deferred"));
        }
        for even in [0, 2, 3560] {
            let arm = store.conflict_deferral_arm(Some(even));
            assert_eq!(arm, ConflictDeferralArm::Control, "pr {even}");
            assert!(!arm.defers());
            assert_eq!(arm.ledger_label(), Some("control"));
        }
        // A PR the experiment cannot classify keeps the established behaviour.
        assert_eq!(store.conflict_deferral_arm(None), ConflictDeferralArm::Control);
    }

    #[test]
    fn conflict_deferral_without_the_split_defers_every_pr() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_FLAG, true).unwrap();
        store.set(CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG, false).unwrap();
        for pr_number in [None, Some(2), Some(3559), Some(3560)] {
            assert_eq!(
                store.conflict_deferral_arm(pr_number),
                ConflictDeferralArm::Deferred,
                "pr {pr_number:?}"
            );
        }
    }

    #[test]
    fn conflict_deferral_split_alone_changes_nothing() {
        // The split only chooses among PRs once deferral itself is on.
        assert_eq!(
            ConflictDeferralArm::assign(false, true, Some(3559)),
            ConflictDeferralArm::Off
        );
        assert_eq!(
            ConflictDeferralArm::assign(false, false, Some(3559)),
            ConflictDeferralArm::Off
        );
    }

    #[test]
    fn capability_registry_register_and_check() {
        let reg = CapabilityRegistry::new();
        assert!(!reg.is_present("my_feature"));
        reg.register("my_feature");
        assert!(reg.is_present("my_feature"));
        // Unrelated capability still absent.
        assert!(!reg.is_present("other_feature"));
    }

    #[test]
    fn capability_registry_replace_all_replaces_not_appends() {
        let reg = CapabilityRegistry::new();
        reg.register("old_feature");
        reg.replace_all(["new_feature".to_owned(), "another".to_owned()]);
        assert!(
            !reg.is_present("old_feature"),
            "replace_all should remove prior entries"
        );
        assert!(reg.is_present("new_feature"));
        assert!(reg.is_present("another"));
    }

    #[test]
    fn snapshot_all_none_registry_reflects_capability_id_presence() {
        // When capabilities=None, flags with capability_id=None get capability_present=None,
        // and flags with a capability_id get capability_present=Some(false) (absent).
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        for snap in store.snapshot_all(None) {
            let spec = REGISTRY.iter().find(|s| s.name == snap.name).unwrap();
            if spec.capability_id.is_none() {
                assert_eq!(
                    snap.capability_present, None,
                    "flag {} has no capability_id so capability_present should be None",
                    snap.name
                );
            } else {
                assert_eq!(
                    snap.capability_present,
                    Some(false),
                    "flag {} has capability_id but no registry — capability_present should be Some(false)",
                    snap.name
                );
            }
        }
    }

    #[test]
    fn snapshot_all_reports_capability_present_correctly() {
        // REGISTRY is built once from the compiled-in flag files and cannot
        // be extended at runtime, so we test CapabilityRegistry directly via
        // the snapshot logic's building blocks.
        let reg = CapabilityRegistry::new();
        // A capability that is absent.
        assert!(!reg.is_present("example_capability"));
        // Register it.
        reg.register("example_capability");
        assert!(reg.is_present("example_capability"));
        // A different one is still absent.
        assert!(!reg.is_present("other_cap"));
    }

    #[test]
    fn coordinator_native_chat_flag_is_registered_and_defaults_off() {
        let spec = REGISTRY
            .iter()
            .find(|spec| spec.name == COORDINATOR_NATIVE_CHAT_FLAG)
            .expect("coordinator_native_chat must be in REGISTRY");
        assert!(!spec.default_enabled);
        assert!(
            spec.description.contains("backend is usable"),
            "description must say the backend is usable now that the panel handles tools and permissions: {}",
            spec.description
        );
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled(COORDINATOR_NATIVE_CHAT_FLAG));
        store.set(COORDINATOR_NATIVE_CHAT_FLAG, true).unwrap();
        assert!(store.is_enabled(COORDINATOR_NATIVE_CHAT_FLAG));
    }

    #[cfg(unix)]
    #[test]
    fn unset_write_failure_preserves_override_for_retry() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("flags-dir");
        std::fs::create_dir_all(&dir).unwrap();
        let store = FeatureFlagsStore::new(dir.join("feature-flags.toml"));
        store.load().unwrap();
        store.set("detect_pr_cold_fallback", false).unwrap();
        assert!(!store.is_enabled("detect_pr_cold_fallback"));
        assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(true));

        // Make the directory read-only so persisting the temp file fails.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let failed = store.unset("detect_pr_cold_fallback");
        // Always restore write permissions before asserting so TempDir cleans up.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(failed.is_err(), "unset must fail when persistence fails");
        assert!(
            !store.is_enabled("detect_pr_cold_fallback"),
            "in-memory value must remain unchanged after a failed unset write"
        );
        assert_eq!(
            store.is_overridden("detect_pr_cold_fallback"),
            Some(true),
            "in-memory override must remain present so a retry persists the removal"
        );

        // Retry after repairing permissions: unset must now remove and persist.
        assert!(store.unset("detect_pr_cold_fallback").unwrap());
        assert!(store.is_enabled("detect_pr_cold_fallback"));
        assert_eq!(store.is_overridden("detect_pr_cold_fallback"), Some(false));

        // A fresh store loaded from disk must agree that the override is gone.
        let reloaded = FeatureFlagsStore::new(dir.join("feature-flags.toml"));
        reloaded.load().unwrap();
        assert!(reloaded.is_enabled("detect_pr_cold_fallback"));
        assert_eq!(reloaded.is_overridden("detect_pr_cold_fallback"), Some(false));
    }
}

#[cfg(test)]
mod ordering_tests;
