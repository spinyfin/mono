//! Effort-level → dispatch knobs (model, effort value, prompt addendum) resolved
//! against the selected driver's [`boss_engine_driver::ModelMenu`]. The per-driver tables
//! live in each driver's static descriptor; this module owns the resolution
//! precedence logic (design §Q2 / §Q3 / §Mix-and-match).

use std::fmt;
use std::path::Path;

use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, TaskKind};

use boss_engine_driver::DriverRegistry;

pub mod launch_rules;
pub use launch_rules::{
    ReviewRoleDefaults, ReviewSpawnRole, is_ci_fix_standard_reasoning, lower_effort_floored_at_small,
    review_role_defaults,
};

pub mod sol {
    //! Codex's automatic Sol selection: the standard model for eligible work. Explicit model and pool policies remain separate.

    use boss_protocol::{
        DRIVER_SLUG_CODEX, EffortLevel, ExecutionKind, ReasoningMode, ReviewBatchPhase, ReviewProfile, TaskKind,
    };

    pub use boss_engine_driver::codex::{ASTRA_MODEL, SOL_MODEL};
    pub const DEFAULT_SOL_PERCENTAGE: u8 = 100;

    /// Investigation and design always win over revision provenance.
    pub fn eligible(
        effort: Option<EffortLevel>,
        reasoning: Option<ReasoningMode>,
        kind: Option<TaskKind>,
        execution_kind: &ExecutionKind,
        created_via: &str,
    ) -> bool {
        if reasoning != Some(ReasoningMode::Standard)
            || matches!(
                kind,
                Some(TaskKind::Design | TaskKind::DesignPostmortem | TaskKind::Investigation)
            )
            || !matches!(
                execution_kind,
                ExecutionKind::TaskImplementation
                    | ExecutionKind::ChoreImplementation
                    | ExecutionKind::RevisionImplementation
                    | ExecutionKind::CiRemediation
                    | ExecutionKind::ConflictResolution
                    | ExecutionKind::AutomationTriage
            )
        {
            return false;
        }
        let engine_revision = kind == Some(TaskKind::Revision)
            && [
                boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
                boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
                boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
            ]
            .iter()
            .any(|prefix| created_via.starts_with(prefix));
        engine_revision || matches!(effort, Some(EffortLevel::Trivial | EffortLevel::Small))
    }

    pub fn use_sol(eligible: bool, prior_sol_failure: bool, bucket: u8, percentage: u8) -> bool {
        eligible && !prior_sol_failure && bucket < percentage
    }

    /// Codex Light/Standard pre-merge review members route to Sol; post-merge
    /// and Deep reviews, and non-Codex drivers, keep their tier model.
    pub fn review_member_model(driver: &str, phase: ReviewBatchPhase, profile: ReviewProfile) -> Option<&'static str> {
        (driver == DRIVER_SLUG_CODEX
            && phase == ReviewBatchPhase::PreMerge
            && matches!(profile, ReviewProfile::Light | ReviewProfile::Standard))
        .then_some(SOL_MODEL)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn routing_table_covers_every_effort_reasoning_and_kind() {
            for effort in [
                EffortLevel::Trivial,
                EffortLevel::Small,
                EffortLevel::Medium,
                EffortLevel::Large,
                EffortLevel::Max,
            ] {
                for reasoning in [ReasoningMode::Standard, ReasoningMode::Investigation] {
                    for kind in TaskKind::ALL {
                        let expected = reasoning == ReasoningMode::Standard
                            && matches!(effort, EffortLevel::Trivial | EffortLevel::Small)
                            && !matches!(
                                kind,
                                TaskKind::Design | TaskKind::DesignPostmortem | TaskKind::Investigation
                            );
                        assert_eq!(
                            eligible(
                                Some(effort),
                                Some(reasoning),
                                Some(kind.clone()),
                                &ExecutionKind::TaskImplementation,
                                "human"
                            ),
                            expected,
                            "{effort:?}/{reasoning:?}/{kind:?}"
                        );
                        for provenance in ["ci-fix:check", "merge-conflict:head", "pr_review:verdict"] {
                            assert_eq!(
                                eligible(
                                    Some(effort),
                                    Some(reasoning),
                                    Some(TaskKind::Revision),
                                    &ExecutionKind::RevisionImplementation,
                                    provenance
                                ),
                                reasoning == ReasoningMode::Standard
                            );
                        }
                    }
                }
            }
            assert!(!eligible(None, None, None, &ExecutionKind::TaskImplementation, "human"));
            for kind in [
                ExecutionKind::PrReview,
                ExecutionKind::PrReviewGuide,
                ExecutionKind::ProductDesign,
                ExecutionKind::ProjectDesign,
                ExecutionKind::InvestigationImplementation,
                ExecutionKind::AnswerAgent,
            ] {
                assert!(!eligible(
                    Some(EffortLevel::Small),
                    Some(ReasoningMode::Standard),
                    Some(TaskKind::Task),
                    &kind,
                    "human"
                ));
            }
            let (effort, reasoning) = crate::automation_triage_model_defaults();
            assert!(eligible(
                Some(effort),
                Some(reasoning),
                None,
                &ExecutionKind::AutomationTriage,
                "human"
            ));
        }

        #[test]
        fn percentage_endpoints_and_failure_override() {
            for bucket in 0..100 {
                assert!(!use_sol(true, false, bucket, 0));
                assert!(use_sol(true, false, bucket, 100));
                assert!(!use_sol(true, true, bucket, 100));
                assert!(!use_sol(false, false, bucket, 100));
                assert_eq!(use_sol(true, false, bucket, 50), bucket < 50);
                assert!(use_sol(true, false, bucket, DEFAULT_SOL_PERCENTAGE));
            }
        }

        #[test]
        fn review_member_sol_applies_only_to_codex_pre_merge_light_and_standard() {
            assert_eq!(
                review_member_model("codex", ReviewBatchPhase::PreMerge, ReviewProfile::Light),
                Some(SOL_MODEL)
            );
            assert_eq!(
                review_member_model("codex", ReviewBatchPhase::PreMerge, ReviewProfile::Standard),
                Some(SOL_MODEL)
            );
            assert_eq!(
                review_member_model("codex", ReviewBatchPhase::PreMerge, ReviewProfile::Deep),
                None
            );
            assert_eq!(
                review_member_model("codex", ReviewBatchPhase::PostMerge, ReviewProfile::Light),
                None
            );
            assert_eq!(
                review_member_model("claude", ReviewBatchPhase::PreMerge, ReviewProfile::Light),
                None
            );
        }
    }
}

/// Engine default driver used when neither `tasks.driver` nor
/// `products.default_driver` is set (agent-driver design §Mix-and-match).
pub const ENGINE_DEFAULT_DRIVER: &str = "claude";

/// Effort and reasoning used for automation triage so auto-model selection
/// picks the cheap tier on whichever driver traffic allocation chose.
/// Spawn applies these for [`ExecutionKind::AutomationTriage`]; they are
/// not a literal model string.
pub const AUTOMATION_TRIAGE_EFFORT: EffortLevel = EffortLevel::Small;
pub const AUTOMATION_TRIAGE_REASONING: ReasoningMode = ReasoningMode::Standard;

/// Cheap-tier defaults for automation triage. The only place these values
/// are defined; spawn and tests both read them from here.
pub fn automation_triage_model_defaults() -> (EffortLevel, ReasoningMode) {
    (AUTOMATION_TRIAGE_EFFORT, AUTOMATION_TRIAGE_REASONING)
}

/// A resolved driver slug names a driver the current binary's
/// [`DriverRegistry`] does not recognise. Returned by `menu_for_driver_in` /
/// [`resolve_spawn_config`] instead of silently falling back to the Claude
/// menu — a silent fallback is exactly the bug this type exists to prevent
/// (agent-driver design §Mix-and-match): dispatching an unregistered
/// driver's work item against Claude's model table produces Claude model
/// slugs the driver's CLI does not accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDriverError {
    pub driver_slug: String,
}

impl fmt::Display for UnknownDriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "driver '{}' is not registered; cannot resolve its model/effort menu",
            self.driver_slug
        )
    }
}

impl std::error::Error for UnknownDriverError {}

/// Provenance for the driver half of a resolved spawn pair. The precedence is
/// intentionally driver-first: once one of these sources selects a driver,
/// every driver-relative model source is resolved through that driver's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverResolutionSource {
    TaskOverride,
    ProductDefault,
    PoolPolicy,
    TrafficAllocation,
    EngineDefault,
}

impl DriverResolutionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TaskOverride => "task_override",
            Self::ProductDefault => "product_default",
            Self::PoolPolicy => "pool_policy",
            Self::TrafficAllocation => "traffic_allocation",
            Self::EngineDefault => "engine_default",
        }
    }
}

/// Provenance for the model half of a resolved spawn pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelResolutionSource {
    /// Recorded as `sol_experiment` in dispatch events (`spawn_config.model_source`);
    /// the string is kept so earlier and later events stay comparable.
    SolExperiment,
    ExecutionKind,
    TaskOverride,
    DesignInvestigationTier,
    /// The `investigation_routing` treatment moved a design or investigation
    /// run off the design model onto the investigation model.
    InvestigationRouting,
    PoolStrongTier,
    /// The cheap standard tier requested by [`PoolModelTier::Standard`].
    PoolStandardTier,
    Reasoning,
    WorkTypeKind,
    LegacyKindFloor,
    LegacyEffortTable,
    ProductDefault,
    DriverDefaultAfterProductDefaultMismatch,
    DriverDefault,
}

impl ModelResolutionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SolExperiment => "sol_experiment",
            Self::ExecutionKind => "execution_kind",
            Self::TaskOverride => "task_override",
            Self::DesignInvestigationTier => "design_investigation_tier",
            Self::InvestigationRouting => "investigation_routing",
            Self::PoolStrongTier => "pool_strong_tier",
            Self::PoolStandardTier => "pool_standard_tier",
            Self::Reasoning => "reasoning",
            Self::WorkTypeKind => "work_type_kind",
            Self::LegacyKindFloor => "legacy_kind_floor",
            Self::LegacyEffortTable => "legacy_effort_table",
            Self::ProductDefault => "product_default",
            Self::DriverDefaultAfterProductDefaultMismatch => "driver_default_after_product_default_mismatch",
            Self::DriverDefault => "driver_default",
        }
    }
}

/// Provenance for the resolved driver-level effort value on a [`SpawnConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortResolutionSource {
    /// Mapped from the work item's `effort_level` through the driver's menu.
    EffortLevel,
    /// Explicit design `xhigh` reasoning-effort override on the work item.
    DesignXhighOverride,
    /// Step-down applied by the `investigation_routing` experiment.
    InvestigationRouting,
    /// Step-down applied by the `codex_reasoning_effort` experiment.
    CodexReasoningEffort,
    /// Pre-merge review batch member profile.
    ReviewProfile,
    /// Post-merge review batch member profile (fixed `medium` effort).
    PostMergeReviewProfile,
    /// Review batch supervisor profile.
    ReviewSupervisorProfile,
    /// Enforced-fixed `pr_review_guide` profile.
    ReviewGuideProfile,
    /// Driver supports an effort knob, and Boss omitted the flag (or let the
    /// driver's own default apply).
    DriverDefault,
    /// The resolved driver or model exposes no effort knob (for example Kiro
    /// `amazon-ergo` or a driver whose `effort_value_for_level` returns `None`).
    NoEffortKnob,
    /// Reconstructed by the startup backfill from a historical `pane_spawned`
    /// event that predates `effort_source`; the event carried an exact
    /// `effort_value` but no source of its own.
    HistoricalDispatchEvent,
}

impl EffortResolutionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EffortLevel => "effort_level",
            Self::DesignXhighOverride => "design_xhigh_override",
            Self::InvestigationRouting => "investigation_routing",
            Self::CodexReasoningEffort => "codex_reasoning_effort",
            Self::ReviewProfile => "review_profile",
            Self::PostMergeReviewProfile => "post_merge_review_profile",
            Self::ReviewSupervisorProfile => "review_supervisor_profile",
            Self::ReviewGuideProfile => "review_guide_profile",
            Self::DriverDefault => "driver_default",
            Self::NoEffortKnob => "no_effort_knob",
            Self::HistoricalDispatchEvent => "dispatch_event",
        }
    }
}

/// Spawn resolution refuses to construct an invalid model/driver pair. The
/// later spawn-time compatibility gate remains a separate defence in depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnResolutionError {
    UnknownDriver(UnknownDriverError),
    IneligibleDesignInvestigationDriver {
        driver: String,
    },
    UnsupportedExplicitEffort {
        driver: String,
        model: String,
        effort: String,
    },
    IncompatibleModel {
        driver: String,
        driver_source: DriverResolutionSource,
        model: String,
        model_source: ModelResolutionSource,
    },
}

impl fmt::Display for SpawnResolutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownDriver(err) => err.fmt(f),
            Self::IneligibleDesignInvestigationDriver { driver } => write!(
                f,
                "driver {driver:?} is ineligible for the dedicated design/investigation tier"
            ),
            Self::UnsupportedExplicitEffort { driver, model, effort } => write!(
                f,
                "model {model:?} for driver {driver:?} does not support explicitly requested effort {effort:?}",
            ),
            Self::IncompatibleModel {
                driver,
                driver_source,
                model,
                model_source,
            } => write!(
                f,
                "model {model:?} from {} is not valid for driver {driver:?} from {}; refusing to resolve an incompatible spawn pair",
                model_source.as_str(),
                driver_source.as_str(),
            ),
        }
    }
}

impl std::error::Error for SpawnResolutionError {}

impl From<UnknownDriverError> for SpawnResolutionError {
    fn from(value: UnknownDriverError) -> Self {
        Self::UnknownDriver(value)
    }
}

/// Resolved dispatch knobs for one worker spawn. The dispatcher
/// builds this once from the row's `effort_level` / `model_override`,
/// the parent product's `default_model`, and the engine default, then
/// uses it to construct the worker's `claude` invocation and the
/// prompt-addendum prefix.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
pub struct SpawnConfig {
    /// The level on the row at dispatch time. `None` when the row is
    /// untagged (legacy rows, or rows the coordinator's heuristic
    /// hasn't run against yet). Carried through to the dispatch
    /// stream so an operator can tell whether a Sonnet-on-`high`
    /// spawn came from `effort_level = small` (deliberate) or from
    /// a fall-through.
    pub effort_level: Option<EffortLevel>,
    /// The capability signal on the row at dispatch time, independent of
    /// [`Self::effort_level`]. `None` when the row was never classified
    /// (created before the column existed, or by an insert path that does not
    /// seed it) — those rows resolve their model through the legacy
    /// kind-floor/effort-table path instead. Carried through to the dispatch
    /// stream so an operator can tell an Opus spawn that came from
    /// `reasoning = investigation` (deliberate) apart from one that came from
    /// `effort_level = large` (a size proxy).
    pub reasoning: Option<ReasoningMode>,
    /// Driver-specific effort knob value (e.g. `claude --effort`'s
    /// `"low"`/`"medium"`/…), resolved from the selected driver's
    /// [`boss_engine_driver::ModelMenu`], including design/investigation tiers.
    /// The explicit design xhigh override takes precedence. Otherwise `None` when the row has no
    /// `effort_level` — per design §Q2 the dispatcher omits the flag
    /// entirely in that case and lets the driver fall through to its own
    /// default.
    pub effort_value: Option<&'static str>,
    /// Which precedence branch selected [`Self::effort_value`].
    #[builder(default = EffortResolutionSource::DriverDefault)]
    pub effort_source: EffortResolutionSource,
    /// Resolved model slug. Always present: the dispatcher passes
    /// `--model <slug>` even for the engine-default fall-through so
    /// the choice is visible on the dispatch stream.
    pub model: String,
    /// Which precedence branch selected [`Self::model`].
    pub model_source: ModelResolutionSource,
    /// Resolved driver slug (agent-driver design §Mix-and-match).
    /// Production precedence: fixed pool policy → `tasks.driver` →
    /// `products.default_driver` → recorded traffic allocation →
    /// `ENGINE_DEFAULT_DRIVER`.
    /// Always present so the spawn path always knows which agent CLI to invoke.
    pub driver: String,
    /// Which precedence branch selected [`Self::driver`].
    pub driver_source: DriverResolutionSource,
    /// Per-level prompt addendum to prepend to `.claude/initial-prompt.txt`.
    /// `None` when the level has no addendum (or no level is set).
    pub prompt_addendum: Option<&'static str>,
    /// Canonical text of the experiment arm set this launch runs under
    /// (`boss_feature_flags::ExperimentArmSet::encode`), carried to the dispatch
    /// site that stamps the launch record and the `pane_spawned` event. It is
    /// opaque here: this crate resolves the spawn knobs and never reads an arm.
    /// `{}` records that nothing was running. `None` when the runner that
    /// produced this config does not run experiments, which leaves the launch
    /// record's arms "not recorded".
    pub experiment_arms: Option<String>,
    /// Sorted keys of registered experiments whose run-level predicate this
    /// launch matched (evaluated against un-overridden launch inputs,
    /// independent of arm, so both treatment and control runs are tagged).
    /// `Some(vec![])` records that predicates were evaluated and none matched;
    /// `None` leaves `work_runs.experiment_matches` NULL.
    pub matched_experiments: Option<Vec<String>>,
    /// Whether enabling investigation routing changes this launch's model or
    /// effort, independent of its arm. Absent for older/custom launchers.
    pub investigation_routing_qualifies: Option<bool>,
}

impl SpawnConfig {
    /// The driver-level effort value to persist on durable execution records
    /// and `pane_spawned` dispatch events.
    ///
    /// Returns `Some("default")` when the driver supports an effort knob and
    /// Boss omitted the flag so the driver uses its own default
    /// ([`EffortResolutionSource::DriverDefault`]), and `None` only when the
    /// resolved driver or model has no effort knob
    /// ([`EffortResolutionSource::NoEffortKnob`]).
    pub fn persisted_effort_value(&self) -> Option<&'static str> {
        match (self.effort_value, self.effort_source) {
            (Some(value), _) => Some(value),
            (None, EffortResolutionSource::DriverDefault) => Some("default"),
            (None, _) => None,
        }
    }

    /// Worker spawn line sent into the worker's tmux pane as its
    /// initial input. Resolves [`Self::driver`] against the
    /// default [`DriverRegistry`] and delegates to that driver's
    /// [`AgentDriver::spawn_invocation`] (Spawn capability) — never a
    /// hardcoded concrete driver type.
    ///
    /// Kept here so callers that hold a `SpawnConfig` (primarily tests) do not
    /// need to construct a driver instance directly. Production spawn paths
    /// that already hold a registry reuse [`Self::spawn_command_in`] so the
    /// same resolved driver instance is shared with the capability gate.
    ///
    /// # Panics
    ///
    /// Panics when `self.driver` is not registered. `resolve_spawn_config`
    /// already refuses unregistered slugs, so a config produced by that
    /// path cannot hit this; hand-built configs in tests must use a
    /// registered slug (or call [`Self::spawn_command_in`] with an extended
    /// registry).
    pub fn claude_invocation(&self, non_opus_auto_mode: bool, settings_path: Option<&Path>) -> String {
        self.spawn_command_in(&DriverRegistry::default(), non_opus_auto_mode, settings_path)
            .unwrap_or_else(|err| {
                panic!(
                    "SpawnConfig::claude_invocation: {err} (slug came from SpawnConfig.driver; \
                     use resolve_spawn_config / spawn_command_in with a registry that has it)"
                )
            })
    }

    /// [`Self::claude_invocation`] against a caller-supplied registry.
    ///
    /// The registry-injection seam (`*_in`) lets a test register a second
    /// driver and prove the spawn command comes from that driver's
    /// `spawn_invocation`, not Claude's — and lets a production caller that
    /// already built a registry for the capability gate reuse it.
    pub fn spawn_command_in(
        &self,
        registry: &DriverRegistry,
        non_opus_auto_mode: bool,
        settings_path: Option<&Path>,
    ) -> Result<String, UnknownDriverError> {
        // No permission-mode override on this convenience wrapper: the
        // capability-restricted answer-agent path spawns via
        // `AgentDriver::spawn_invocation` on the resolved driver directly
        // (see `runner/pane_spawn.rs`).
        let driver = registry.get(&self.driver).ok_or_else(|| UnknownDriverError {
            driver_slug: self.driver.clone(),
        })?;
        Ok(driver
            .spawn_invocation(boss_engine_driver::SpawnRequest {
                model: &self.model,
                effort: self.effort_value,
                settings_path,
                non_opus_auto_mode,
                permission_mode_override: None,
                run_id: None,
            })
            .command)
    }
}

/// Returns `true` iff the resolved model slug belongs to the Opus family.
/// Matching is liberal and case-insensitive: any id that contains the
/// substring `"opus"` counts as Opus. Non-Opus models (Haiku, Sonnet, …)
/// return `false`.
pub fn model_is_opus(model: &str) -> bool {
    model.to_ascii_lowercase().contains("opus")
}

/// Returns `true` iff the resolved model slug belongs to the Fable family
/// (the highest-tier model, above Opus). Matching is case-insensitive: any
/// id that contains the substring `"fable"` counts as Fable.
pub fn model_is_fable(model: &str) -> bool {
    model.to_ascii_lowercase().contains("fable")
}

/// Returns `true` iff the model requires `--permission-mode auto` due to its
/// tier (Fable or Opus). Delegates to the Claude driver's family classifier.
pub fn model_requires_auto_permissions(model: &str) -> bool {
    model_is_opus(model) || model_is_fable(model)
}

/// Resolve the agent driver (agent-driver design §Mix-and-match precedence):
/// 1. `tasks.driver` (when non-empty after trim).
/// 2. `products.default_driver` (when non-empty after trim).
/// 3. [`ENGINE_DEFAULT_DRIVER`] (`"claude"`).
pub fn resolve_driver(task_driver: Option<&str>, product_default_driver: Option<&str>) -> String {
    if let Some(d) = task_driver.map(str::trim).filter(|s| !s.is_empty()) {
        return d.to_owned();
    }
    if let Some(d) = product_default_driver.map(str::trim).filter(|s| !s.is_empty()) {
        return d.to_owned();
    }
    ENGINE_DEFAULT_DRIVER.to_owned()
}

/// Returns `true` when `model` under `menu` exposes a configurable effort knob.
/// Returns `false` when the driver's `effort_value_for_level` returns `None` for
/// every level, or when `menu.resolve_model_effort` strips effort to `None` for
/// `model` (for example Kiro `amazon-ergo`).
pub fn model_supports_effort_knob(menu: &boss_engine_driver::ModelMenu, model: &str) -> bool {
    let probe = [
        EffortLevel::Medium,
        EffortLevel::Small,
        EffortLevel::Large,
        EffortLevel::Trivial,
        EffortLevel::Max,
    ]
    .into_iter()
    .find_map(|level| (menu.effort_value_for_level)(level));
    let Some(sample_effort) = probe else {
        return false;
    };
    match menu.resolve_model_effort {
        Some(resolve) => resolve(model, Some(sample_effort)).1.is_some(),
        None => true,
    }
}

/// Resolve the [`boss_engine_driver::ModelMenu`] for the given driver slug
/// via the caller-supplied [`DriverRegistry`] (design §Mix-and-match,
/// "Copilot: its own menu, 3-value effort").
///
/// Returns [`UnknownDriverError`] when `driver_slug` names a driver the
/// registry does not recognise, rather than falling back to the Claude
/// menu: resolving a non-Claude driver's effort level against Claude's
/// model table would produce Claude model slugs its CLI does not accept.
///
/// Takes the registry by reference rather than always constructing
/// [`DriverRegistry::default`] so callers that also need the registry for
/// their own purposes (e.g. [`resolve_spawn_config_in`]'s caller building
/// one for a capability gate) can build it once and reuse it; tests use the
/// same seam to register a second stub driver and assert resolution is
/// genuinely per-slug rather than hardcoded to Claude.
fn menu_for_driver_in(
    registry: &DriverRegistry,
    driver_slug: &str,
) -> Result<boss_engine_driver::ModelMenu, UnknownDriverError> {
    registry
        .get(driver_slug)
        .map(|driver| driver.descriptor().model_menu)
        .ok_or_else(|| UnknownDriverError {
            driver_slug: driver_slug.to_owned(),
        })
}

/// True when the row receives the dedicated design/investigation tier. The
/// `DesignPostmortem` exclusion is structural, not a name match: its distinct
/// task kind is always ordinary-tier work, even if a caller later writes an
/// investigation reasoning value onto it.
pub fn is_design_or_investigation_tier(kind: Option<&TaskKind>, reasoning: Option<ReasoningMode>) -> bool {
    !matches!(kind, Some(TaskKind::DesignPostmortem))
        && (matches!(kind, Some(TaskKind::Design)) || reasoning == Some(ReasoningMode::Investigation))
}

/// Resolve dispatch knobs. The dedicated design/investigation tier is
/// evaluated after explicit task and pool overrides and resolves through the
/// selected driver's menu. `DesignPostmortem` is excluded by its distinct task kind.
/// The tier model can depend on effort: Claude investigation reasoning uses
/// Opus through medium and Fable for large, max or unset effort. Tier selection preserves the
/// row's effort mapping; the explicit design
/// xhigh override still takes precedence over that mapping.
///
/// Optional driver work-type tables refine standard effort and can select an
/// execution role after explicit pins and before pool/row defaults.
/// Ordinary rows on drivers without that table use this precedence:
/// 1. `tasks.model_override` (when non-empty after trim).
/// 2. `pool_model_override` — the owning pool's override, expressed as a
///    driver-relative [`PoolModelTier`] rather than a literal model slug.
///    The review pool sets this to [`PoolModelTier::Strong`] unconditionally.
///    For drivers with a
///    `work_type_policy`, [`PoolModelTier::Strong`] resolves to
///    `policy.pool_fallback_model` (e.g. Hydrogen on Antigravity) while named
///    review and design execution roles are already selected by
///    `work_type_policy.execution_model` before step 2. Otherwise it resolves
///    through the *selected driver's* menu the same way step 3 does (via
///    [`boss_engine_driver::ModelMenu::model_for_reasoning`]) — so a Claude
///    reviewer still lands on Opus and a Codex reviewer lands on Codex's own
///    strong-tier model, never on a literal `"opus"` a non-Claude CLI
///    rejects. Reviewer agents get the strong tier regardless of the row's
///    effort level. [`PoolModelTier::Standard`] is the cheap counterpart
///    (progression runs): `model_for_reasoning(Standard)` on the selected
///    driver, never the design/investigation tier. Pass `None` for main-pool
///    and automation-pool executions (triage uses small effort and standard
///    reasoning instead of a pool tier).
/// 3. `tasks.reasoning` — the capability signal, from the selected driver's
///    [`boss_engine_driver::ModelMenu::model_for_reasoning`]. **This is the
///    lever that decides the model for every classified row**, and it does not
///    consult `effort_level` in either direction: a `small` row with
///    `reasoning = investigation` reaches Opus without inflating its effort,
///    and a `large` row with `reasoning = standard` stays on Sonnet because it
///    is big, not hard. Steps 4-6 below are reached only by rows where this is
///    `None`.
/// 4. Legacy kind floor — an unclassified `DesignPostmortem` or
///    `Investigation` reaches the selected driver's investigation tier. This
///    preserves dispatch for rows created before `reasoning` was stored;
///    original designs are handled by the dedicated tier above.
/// 5. Effort-level default — from the selected driver's model menu.
/// 6. `products.default_model` (when non-empty after trim). Because it is a
///    default rather than a row pin, it yields to step 7 when the selected
///    driver does not recognise it; the provenance records that substitution.
/// 7. Driver's engine-default model (from [`boss_engine_driver::ModelMenu::engine_default`]).
///
/// Steps 4 and 5 are the pre-`reasoning` behaviour, preserved verbatim for
/// unclassified rows. That is deliberate: an in-flight row must not be
/// silently re-modelled by this change landing, only by something explicitly
/// setting its `reasoning`.
///
/// The effort value and prompt addendum follow `effort_level` only via the
/// driver's menu; none of `model_override`, `pool_model_override`,
/// `reasoning`, or the kind floor changes them (design §Q3: "a user who
/// overrides to Haiku on a `medium` row is asking 'use Haiku for this one,'
/// not 'treat this as a trivial.'"). This is the same separation from the
/// other side: `reasoning` moves the model without touching how much runway
/// the worker gets, and `effort_level` moves the runway without touching the
/// model.
///
/// Returns [`SpawnResolutionError`] when the resolved driver is unregistered,
/// a row-level model override is incompatible with it, or a driver's own menu
/// produces an invalid model. No incompatible [`SpawnConfig`] is returned.
pub fn resolve_spawn_config(input: &SpawnResolutionInput) -> Result<SpawnConfig, SpawnResolutionError> {
    resolve_spawn_config_in(&DriverRegistry::default(), input)
}

/// Pool-level model-tier override (`resolve_spawn_config` precedence step 2).
///
/// Expressed as a driver-relative tier rather than a literal model slug so a
/// pool override composes correctly across drivers: a hardcoded model name
/// from one driver's vocabulary (e.g. Claude's `"opus"`) is not a model any
/// other driver's CLI accepts, so applying it before the resolved driver's
/// [`boss_engine_driver::ModelMenu`] is consulted reaches the wrong CLI
/// verbatim — the bug this type exists to prevent (every review-pool
/// execution on a non-Claude driver 400ing before the model emits a token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolModelTier {
    /// The strong/high-capability tier for the resolved driver. Drivers with a
    /// `work_type_policy` resolve this to `policy.pool_fallback_model` (after
    /// `work_type_policy.execution_model` has already selected named review and
    /// design roles). Other drivers reach it via
    /// [`boss_engine_driver::ModelMenu::model_for_reasoning`]`(`[`ReasoningMode::Investigation`]`)`.
    /// The review pool requests this tier unconditionally.
    Strong,
    /// The cheap standard tier for the resolved driver, reached via
    /// [`boss_engine_driver::ModelMenu::model_for_reasoning`]`(`[`ReasoningMode::Standard`]`)`
    /// (Sonnet on Claude). Progression runs request this unconditionally:
    /// they are short triage that acts through restricted verbs, so their
    /// model never follows the target row's reasoning, effort or pin.
    Standard,
}

/// Inputs to [`resolve_spawn_config_in`], grouped into one type per the
/// repo's builder convention (`CLAUDE.md`, "Builder pattern convention") so
/// additive fields don't touch every call site. All fields are optional —
/// see [`resolve_spawn_config`]'s doc comment for what each one means and
/// how they combine.
#[derive(Debug, Clone, Default, bon::Builder)]
pub struct SpawnResolutionInput<'a> {
    pub execution_kind: Option<&'a ExecutionKind>,
    pub created_via: Option<&'a str>,
    pub effort_level: Option<EffortLevel>,
    /// Explicit row-level model pin. It takes precedence over the dedicated
    /// design/investigation tier as a deliberate human escape hatch.
    pub model_override: Option<&'a str>,
    pub pool_model_override: Option<PoolModelTier>,
    pub product_default_model: Option<&'a str>,
    pub task_driver: Option<&'a str>,
    pub product_default_driver: Option<&'a str>,
    pub pool_policy_driver: Option<&'a str>,
    pub allocated_driver: Option<&'a str>,
    pub kind: Option<&'a TaskKind>,
    pub reasoning: Option<ReasoningMode>,
    #[builder(default)]
    pub design_reasoning_effort_xhigh: bool,
    /// The `investigation_routing` treatment: a design or investigation run on
    /// a driver whose [`boss_engine_driver::ModelMenu::investigation_routing`]
    /// supplies a step-down goes one step down. Applies only where the
    /// design/investigation tier itself chose the model, and never to CI-fix
    /// revisions (which keep the tier their provenance assigns), so a model
    /// pin, a pool tier, a CI-fix revision and every other driver resolve as
    /// they always did. The explicit design `xhigh` setting still wins over
    /// the effort step.
    #[builder(default)]
    pub investigation_routing: bool,
    /// The `codex_reasoning_effort` treatment: a `standard`-reasoning coding
    /// run on the `codex` driver lowers its resolved `model_reasoning_effort`
    /// one rung down (floored at `"low"`), keeping the model, effort level, and
    /// prompt addendum unchanged.
    #[builder(default)]
    pub codex_reasoning_effort: bool,
}

/// Execution kinds eligible for the `codex_reasoning_effort` step-down:
/// coding runs in a PR family (filed work, review-finding revisions, CI fixes,
/// conflict resolutions). Reviews, review guides, progression, triage, design,
/// and investigation runs are excluded.
pub fn is_codex_reasoning_effort_execution_kind(kind: &ExecutionKind) -> bool {
    matches!(
        kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::CiRemediation
            | ExecutionKind::ConflictResolution
    )
}

/// [`resolve_spawn_config`], resolved against a caller-supplied registry
/// instead of always constructing [`DriverRegistry::default`]. Lets a
/// caller that also needs the registry for its own purposes (e.g.
/// `compose_worker_spawn`'s capability gate) build it once and reuse it.
pub fn resolve_spawn_config_in(
    registry: &DriverRegistry,
    input: &SpawnResolutionInput,
) -> Result<SpawnConfig, SpawnResolutionError> {
    resolve_spawn_config_in_with_evidence(registry, input, &mut Some("not_evaluated"))
}

/// Resolve policy and report the investigation-routing decision at its gate.
/// `None` means a model or effort treatment was applied.
pub fn resolve_spawn_config_in_with_evidence(
    registry: &DriverRegistry,
    input: &SpawnResolutionInput,
    routing_reason: &mut Option<&'static str>,
) -> Result<SpawnConfig, SpawnResolutionError> {
    let (mut driver, mut driver_source) =
        if let Some(driver) = input.pool_policy_driver.map(str::trim).filter(|s| !s.is_empty()) {
            (driver.to_owned(), DriverResolutionSource::PoolPolicy)
        } else if let Some(driver) = input.task_driver.map(str::trim).filter(|s| !s.is_empty()) {
            (driver.to_owned(), DriverResolutionSource::TaskOverride)
        } else if let Some(driver) = input.product_default_driver.map(str::trim).filter(|s| !s.is_empty()) {
            (driver.to_owned(), DriverResolutionSource::ProductDefault)
        } else if let Some(driver) = input.allocated_driver.map(str::trim).filter(|s| !s.is_empty()) {
            (driver.to_owned(), DriverResolutionSource::TrafficAllocation)
        } else {
            (ENGINE_DEFAULT_DRIVER.to_owned(), DriverResolutionSource::EngineDefault)
        };
    let mut menu = menu_for_driver_in(registry, &driver)?;
    let effort_level = input.effort_level;

    let design_or_investigation_tier = is_design_or_investigation_tier(input.kind, input.reasoning);
    if design_or_investigation_tier
        && menu.design_investigation_model.is_none()
        && matches!(
            driver_source,
            DriverResolutionSource::ProductDefault | DriverResolutionSource::EngineDefault
        )
    {
        driver = ENGINE_DEFAULT_DRIVER.to_owned();
        driver_source = DriverResolutionSource::EngineDefault;
        menu = menu_for_driver_in(registry, &driver)?;
    }
    let tier_applies = design_or_investigation_tier
        && input.model_override.map(str::trim).is_none_or(str::is_empty)
        && input.pool_model_override.is_none();
    let execution_model = menu
        .work_type_policy
        .and_then(|policy| policy.execution_model(input.execution_kind, input.created_via));
    let (mut model, mut model_source) = if let Some(m) = input.model_override.map(str::trim).filter(|s| !s.is_empty()) {
        (m.to_owned(), ModelResolutionSource::TaskOverride)
    } else if let Some(model) = execution_model {
        (model.to_owned(), ModelResolutionSource::ExecutionKind)
    } else if let Some(PoolModelTier::Strong) = input.pool_model_override {
        // Work-type policies can keep generic automation cheap. Specific review
        // and design execution roles were already selected above.
        (
            menu.work_type_policy
                .map(|policy| policy.pool_fallback_model)
                .unwrap_or_else(|| (menu.model_for_reasoning)(ReasoningMode::Investigation))
                .to_owned(),
            ModelResolutionSource::PoolStrongTier,
        )
    } else if let Some(PoolModelTier::Standard) = input.pool_model_override {
        (
            (menu.model_for_reasoning)(ReasoningMode::Standard).to_owned(),
            ModelResolutionSource::PoolStandardTier,
        )
    } else if tier_applies {
        let model = menu
            .design_investigation_model
            .ok_or_else(|| SpawnResolutionError::IneligibleDesignInvestigationDriver { driver: driver.clone() })?;
        (
            model(input.reasoning, effort_level).to_owned(),
            ModelResolutionSource::DesignInvestigationTier,
        )
    } else if let Some((_, model)) = menu
        .work_type_policy
        .and_then(|policy| policy.kind_models.iter().find(|(kind, _)| Some(kind) == input.kind))
    {
        ((*model).to_owned(), ModelResolutionSource::WorkTypeKind)
    } else if let Some(reasoning) = input.reasoning {
        // Drivers may refine standard work by effort; investigation keeps its tier.
        let model = match (reasoning, menu.work_type_policy) {
            (ReasoningMode::Standard, Some(policy)) => (policy.standard_model_for_effort)(effort_level),
            _ => (menu.model_for_reasoning)(reasoning),
        };
        (model.to_owned(), ModelResolutionSource::Reasoning)
    } else if matches!(input.kind, Some(TaskKind::DesignPostmortem | TaskKind::Investigation)) {
        (
            (menu.model_for_reasoning)(ReasoningMode::Investigation).to_owned(),
            ModelResolutionSource::LegacyKindFloor,
        )
    } else if let Some(level) = effort_level {
        (
            (menu.default_model_for_level)(level).to_owned(),
            ModelResolutionSource::LegacyEffortTable,
        )
    } else if let Some(pd) = input.product_default_model.map(str::trim).filter(|s| !s.is_empty()) {
        (pd.to_owned(), ModelResolutionSource::ProductDefault)
    } else {
        (menu.engine_default.to_owned(), ModelResolutionSource::DriverDefault)
    };

    // The `investigation_routing` treatment. Gated on the model having come
    // from the design/investigation tier (so every pin and pool tier that
    // outranks it is untouched), on not being a CI-fix revision (so CI-fix
    // revisions keep the tier their provenance assigns), and on the driver's
    // `ModelMenu` supplying a routing function.
    let is_ci_fix = input
        .created_via
        .is_some_and(|cv| cv.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX));
    let potential_routing = (!is_ci_fix && model_source == ModelResolutionSource::DesignInvestigationTier)
        .then_some(menu.investigation_routing)
        .flatten()
        .map(|route| route(effort_level));
    let explicit_xhigh = input.design_reasoning_effort_xhigh
        && matches!(input.kind, Some(TaskKind::Design))
        && input.pool_model_override.is_none();
    let investigation_routing_qualifies = potential_routing.is_some_and(|route| {
        route.model.is_some_and(|routed| routed != model)
            || (!explicit_xhigh
                && route
                    .effort_value
                    .is_some_and(|routed| Some(routed) != effort_level.and_then(|l| (menu.effort_value_for_level)(l))))
    });
    let routing = potential_routing.filter(|_| input.investigation_routing);
    *routing_reason = if !input.investigation_routing {
        Some("not_treated")
    } else if is_ci_fix {
        Some("ci_fix")
    } else if model_source != ModelResolutionSource::DesignInvestigationTier {
        Some("model_precedence")
    } else if menu.investigation_routing.is_none() {
        Some("driver")
    } else if investigation_routing_qualifies {
        None
    } else {
        Some("effort_unchanged")
    };
    if let Some(routed_model) = routing
        .and_then(|routing| routing.model)
        .filter(|routed| *routed != model)
    {
        model = routed_model.to_owned();
        model_source = ModelResolutionSource::InvestigationRouting;
    }

    // A product model is a default, not a row-level pin. When traffic
    // allocation or a live driver pin selects a driver with a different
    // model vocabulary, the driver takes precedence and supplies its own
    // default. This substitution is explicit in `model_source` and therefore
    // in spawn-resolution logs/events. A task-level model override remains a
    // hard configuration error instead of being silently discarded.
    if model_source == ModelResolutionSource::ProductDefault && !menu.accepts_model(&model) {
        model = menu.engine_default.to_owned();
        model_source = ModelResolutionSource::DriverDefaultAfterProductDefaultMismatch;
    }

    // Only an engine default can yield to model ownership here, and only when
    // the current engine default does not already natively own the model.
    // Traffic allocations are revalidated against the split before launch;
    // choosing another driver here would bypass its share and eligibility
    // constraints.
    let current_natively_owns_model = registry.get(&driver).is_some_and(|d| d.natively_owns_model(&model));
    if model_source == ModelResolutionSource::TaskOverride
        && driver_source == DriverResolutionSource::EngineDefault
        && !current_natively_owns_model
    {
        let replacement = registry.native_owner_for_model(&model).map(str::to_owned);
        if let Some(replacement) = replacement {
            driver = replacement;
            driver_source = DriverResolutionSource::EngineDefault;
            menu = menu_for_driver_in(registry, &driver)?;
        }
    }

    if !menu.accepts_model(&model) {
        return Err(SpawnResolutionError::IncompatibleModel {
            driver,
            driver_source,
            model,
            model_source,
        });
    }

    let (mut raw_effort_value, mut raw_effort_source) = if explicit_xhigh {
        (Some("xhigh"), EffortResolutionSource::DesignXhighOverride)
    } else if let Some(routed) = routing.and_then(|routing| routing.effort_value) {
        (Some(routed), EffortResolutionSource::InvestigationRouting)
    } else if let Some(value) = effort_level.and_then(|l| (menu.effort_value_for_level)(l)) {
        (Some(value), EffortResolutionSource::EffortLevel)
    } else {
        (None, EffortResolutionSource::DriverDefault)
    };
    if input.codex_reasoning_effort
        && driver == boss_protocol::DRIVER_SLUG_CODEX
        && input.reasoning == Some(ReasoningMode::Standard)
        && raw_effort_source == EffortResolutionSource::EffortLevel
        && input.pool_model_override.is_none()
        && input
            .execution_kind
            .is_some_and(is_codex_reasoning_effort_execution_kind)
        && let Some(current) = raw_effort_value
    {
        let lowered = boss_engine_driver::codex::lower_codex_reasoning_effort(current);
        if lowered != current {
            raw_effort_value = Some(lowered);
            raw_effort_source = EffortResolutionSource::CodexReasoningEffort;
        }
    }
    let (model, effort_value) = match menu.resolve_model_effort {
        Some(resolve) => resolve(&model, raw_effort_value),
        None => (model, raw_effort_value),
    };

    if explicit_xhigh && effort_value.is_none() {
        return Err(SpawnResolutionError::UnsupportedExplicitEffort {
            driver,
            model,
            effort: "xhigh".to_owned(),
        });
    }

    let effort_source = if effort_value.is_some() {
        raw_effort_source
    } else if model_supports_effort_knob(&menu, &model) {
        EffortResolutionSource::DriverDefault
    } else {
        EffortResolutionSource::NoEffortKnob
    };

    Ok(SpawnConfig {
        effort_level,
        reasoning: input.reasoning,
        effort_value,
        effort_source,
        model,
        model_source,
        driver,
        driver_source,
        prompt_addendum: effort_level.and_then(|l| (menu.prompt_addendum_for_level)(l)),
        experiment_arms: None,
        matched_experiments: None,
        investigation_routing_qualifies: Some(investigation_routing_qualifies),
    })
}

/// Heuristic-classification audit marker the Planner historically
/// appended to a task's `description` when its `effort_level` was derived
/// by the coordinator's heuristic pass (see `materializer.rs`,
/// `planner.rs`). Prefer the first-class columns
/// `tasks.effort_matched_rule` / `tasks.effort_reasons` for new writes —
/// stuffing this tag into `description` races autostart when applied as a
/// follow-up update after create. The tag remains recognised on read so
/// pre-migration rows and transitional Planner output still classify
/// correctly.
pub const EFFORT_CLASSIFICATION_TAG: &str = "[effort-classification]";

/// Parsed contents of one `[effort-classification] …` audit line (or of
/// the first-class provenance columns that replace it).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EffortClassificationProvenance {
    /// e.g. `"rule 3 (multi-subsystem)"`.
    pub matched_rule: Option<String>,
    /// e.g. `"names protocol types + engine core surfaces"`.
    pub reasons: Option<String>,
}

/// True when the row's `effort_level` was typed by a human rather than
/// derived by the Planner/coordinator heuristic.
///
/// Prefers the first-class `effort_matched_rule` column; falls back to a
/// legacy `[effort-classification]` tag in `description` for rows written
/// before the columns existed. Used by `boss product audit-effort`
/// (design doc `boothby.md`, action 8) to scope its drifted-row re-run to
/// rows a human never hand-set.
pub fn effort_is_hand_set(description: &str, effort_matched_rule: Option<&str>) -> bool {
    if effort_matched_rule.is_some_and(|s| !s.is_empty()) {
        return false;
    }
    !description.contains(EFFORT_CLASSIFICATION_TAG)
}

/// Parse a single `[effort-classification] level=\`…\` matched-rule=\`…\`
/// reasons="…"` line into structured provenance. Returns `None` when the
/// line does not start with [`EFFORT_CLASSIFICATION_TAG`]. Missing keys
/// yield `None` for that field; the level is ignored here because it is
/// already stored as `tasks.effort_level`.
pub fn parse_effort_classification_line(line: &str) -> Option<EffortClassificationProvenance> {
    let line = line.trim();
    if !line.starts_with(EFFORT_CLASSIFICATION_TAG) {
        return None;
    }
    let rest = line[EFFORT_CLASSIFICATION_TAG.len()..].trim();
    Some(EffortClassificationProvenance {
        matched_rule: extract_backtick_field(rest, "matched-rule"),
        reasons: extract_quoted_field(rest, "reasons").or_else(|| extract_backtick_field(rest, "reasons")),
    })
}

/// Strip a trailing (or any) `[effort-classification] …` line and the
/// blank separator before it from `description`, returning the cleaned
/// description plus any parsed provenance. When no audit line is present
/// the description is returned unchanged and provenance is `None`.
pub fn strip_effort_classification_from_description(
    description: &str,
) -> (String, Option<EffortClassificationProvenance>) {
    let Some(idx) = description.find(EFFORT_CLASSIFICATION_TAG) else {
        return (description.to_owned(), None);
    };
    // The audit line is the first line starting at `idx` (may have
    // leading whitespace on that line; `find` lands on the tag itself).
    let after_tag = &description[idx..];
    let line_end = after_tag.find('\n').unwrap_or(after_tag.len());
    let line = after_tag[..line_end].trim();
    let provenance = parse_effort_classification_line(line);
    let clean = description[..idx].trim_end().to_owned();
    (clean, provenance)
}

/// Resolve description + effort provenance for a create path.
///
/// Explicit `matched_rule` / `reasons` win; otherwise any
/// `[effort-classification]` tag in `description` is lifted into the
/// structured fields and stripped from the description so the worker
/// never sees the audit boilerplate. Returns
/// `(clean_description, matched_rule, reasons)`.
pub fn resolve_effort_provenance_for_create(
    description: String,
    explicit_matched_rule: Option<String>,
    explicit_reasons: Option<String>,
) -> (String, Option<String>, Option<String>) {
    let (clean, parsed) = strip_effort_classification_from_description(&description);
    let explicit_rule = normalize_optional_string(explicit_matched_rule);
    let explicit_reasons = normalize_optional_string(explicit_reasons);
    if explicit_rule.is_some() || explicit_reasons.is_some() {
        return (clean, explicit_rule, explicit_reasons);
    }
    if let Some(p) = parsed {
        return (
            clean,
            normalize_optional_string(p.matched_rule),
            normalize_optional_string(p.reasons),
        );
    }
    // No tag, no explicit provenance — keep the original description
    // (which equals `clean` when no tag was present).
    (clean, None, None)
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let t = s.trim();
        if t.is_empty() { None } else { Some(t.to_owned()) }
    })
}

/// Extract `key=\`value\`` from a free-form key=value audit line.
fn extract_backtick_field(haystack: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=`");
    let start = haystack.find(&needle)? + needle.len();
    let end = haystack[start..].find('`')? + start;
    let value = haystack[start..end].trim();
    if value.is_empty() { None } else { Some(value.to_owned()) }
}

/// Extract `key="value"` (double-quoted) from a free-form key=value audit line.
fn extract_quoted_field(haystack: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = haystack.find(&needle)? + needle.len();
    let end = haystack[start..].find('"')? + start;
    let value = haystack[start..end].trim();
    if value.is_empty() { None } else { Some(value.to_owned()) }
}

// ---------------------------------------------------------------------------
// Marker corpus + audit thresholds — design §Q4 + Q4 follow-up
// ---------------------------------------------------------------------------
//
// The marker tables below are the §Q4 rules' string-match
// vocabulary, lifted into code so the `boss product audit-effort`
// report (PR #370 follow-up) can compute per-marker match counts
// against the chore corpus without re-running the coordinator's
// LLM-driven heuristic. They mirror the design exactly:
//
// - `INVESTIGATE_MARKERS`        ← §Q4 rule 2 (→ `large`)
// - `MULTI_SUBSYSTEM_HINTS`      ← §Q4 rule 4 (→ `medium`)
// - `MECHANICAL_EDIT_MARKERS`    ← §Q4 rule 5 (→ `trivial`)
//
// The audit thresholds live in the same module on purpose: the
// dispatcher's effort table (above), the marker corpus, and the
// rates that flag those markers for retune are the same family of
// "knobs we expect to tune without a schema change" called out in
// design §Q2 / Q4. Keeping them in one file means a retune is one
// PR.

/// §Q4 rule 2 marker list — "title or description matches an
/// `investigate` family marker → `large`." Stored verbatim from the
/// design; the matcher is case-insensitive whole-word.
pub const INVESTIGATE_MARKERS: &[&str] = &[
    "investigate",
    "audit",
    "instrument",
    "diagnose",
    "end-to-end",
    "root cause",
    "architect",
    "redesign",
    "migrate",
    "rearchitect",
];

/// §Q4 rule 4 hint list — "title or description names a multi-file
/// or multi-subsystem hint → `medium`." Subsystem names are
/// the module-path vocabulary the design's "spans" / "across"
/// callouts shorthand for; the literal connectors (`across`,
/// `spans`) round out the list. Case-insensitive whole-word match.
pub const MULTI_SUBSYSTEM_HINTS: &[&str] = &[
    "across",
    "spans",
    "engine",
    "cli",
    "protocol",
    "app-macos",
    "cube",
    "bossctl",
];

/// §Q4 rule 5 marker list — "title matches a mechanical-edit
/// marker → `trivial`." Case-insensitive whole-word match against
/// the title (the design specifies title-only; we widen to title +
/// description for the audit so the denominator counts the same
/// way the report's match-counter does — see Q4 follow-up §"What
/// this is NOT" / the report-shape example which lists `cursor`
/// matches by total appearance, not by title-only.).
pub const MECHANICAL_EDIT_MARKERS: &[&str] = &[
    "rename",
    "apply",
    "revert",
    "bump",
    "move",
    "delete",
    "remove",
    "hide",
    "show",
    "pad",
    "align",
    "re-export",
    "gap",
    "cursor",
    "badge",
    "tooltip",
];

/// Above this fraction of `escalations / matches`, the audit report
/// annotates the marker with "consider promoting" — i.e. the marker
/// is firing for rows workers commonly judge bigger than the level
/// it picks. 0.30 = 30%; tune here (one constants module per the
/// design's open question 2) when retuning the marker lists.
pub const UNDER_CLASS_PROMOTE_THRESHOLD: f64 = 0.30;

/// Below this fraction AND above [`WELL_CLASSIFIED_VOLUME_FLOOR`]
/// matches, the audit report annotates the marker as well-classified
/// ("marker holds; level correct"). 0.05 = 5%.
pub const WELL_CLASSIFIED_RATE_CEILING: f64 = 0.05;

/// Minimum match volume for the "marker holds" callout. Below this
/// floor the rate is too noisy to call. Five matches is a single
/// sprint's worth of mono chores per the design's Appendix A
/// frequency notes.
pub const WELL_CLASSIFIED_VOLUME_FLOOR: u32 = 5;

/// The original-level a marker maps to per §Q4. Used by the audit
/// report to label each row with the level the heuristic *would*
/// have picked when the marker fired in isolation. Returns `None`
/// for unknown markers (e.g. a stale entry on a recorded event whose
/// marker has since been removed from the design).
pub fn original_level_for_marker(marker: &str) -> Option<EffortLevel> {
    let m = marker.to_ascii_lowercase();
    if INVESTIGATE_MARKERS.iter().any(|x| *x == m) {
        Some(EffortLevel::Large)
    } else if MULTI_SUBSYSTEM_HINTS.iter().any(|x| *x == m) {
        Some(EffortLevel::Medium)
    } else if MECHANICAL_EDIT_MARKERS.iter().any(|x| *x == m) {
        Some(EffortLevel::Trivial)
    } else {
        None
    }
}

/// Lowercase iterator over every marker in the §Q4 corpus, in
/// rule-2 → rule-4 → rule-5 order. The audit report uses this to
/// scan a chore's title + description and count which markers
/// matched it.
pub fn all_markers() -> impl Iterator<Item = &'static str> {
    INVESTIGATE_MARKERS
        .iter()
        .chain(MULTI_SUBSYSTEM_HINTS.iter())
        .chain(MECHANICAL_EDIT_MARKERS.iter())
        .copied()
}

/// True iff `text` contains `marker` as a whole-word match,
/// case-insensitive. "Whole word" follows the design's
/// `\b<marker>\b` framing: marker characters bordered on each side
/// by either start/end of string OR a boundary character. Boundary
/// characters are everything except ASCII alphanumerics and `_`
/// (which count as inside-a-word — see [`is_marker_word_char`]).
/// The internal hyphens in multi-part markers like §Q4's
/// `end-to-end` and `re-export` sit *inside* the matched span, so
/// they never touch a boundary test; a dash *adjacent* to the marker
/// (e.g. `root-cause` matching `cause`) is a boundary and does match.
pub fn marker_matches_text(marker: &str, text: &str) -> bool {
    if marker.is_empty() || text.len() < marker.len() {
        return false;
    }
    let lower_text = text.to_ascii_lowercase();
    let lower_marker = marker.to_ascii_lowercase();
    let bytes = lower_text.as_bytes();
    let needle = lower_marker.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower_text[start..].find(&lower_marker) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_marker_word_char(bytes[abs - 1]);
        let after_idx = abs + needle.len();
        let after_ok = after_idx >= bytes.len() || !is_marker_word_char(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_marker_word_char(b: u8) -> bool {
    // The markers themselves contain ASCII alphanumerics, dashes
    // (`end-to-end`, `re-export`), and spaces (`root cause`). For the
    // boundary test we treat alphanumerics and `_` as "inside a
    // word"; dashes, spaces, and other punctuation count as
    // boundaries. This keeps `rename` from matching `prerender` and
    // `cursor` from matching `precursor` (alphabetic neighbours), and
    // stops `rename` from matching inside `rename_auth` (underscore is
    // inside-word), but lets `cursor.`, `cursor,`, and `root-cause`
    // match at a dash/punctuation boundary.
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    //! The cases below are the rows in the design's §Q3 precedence
    //! table — change them only when the design changes.

    use super::*;

    // --- menu_for_driver: registry-backed resolution ---
    //
    // These tests register a second, Codex-shaped stub driver — via
    // `DriverRegistry::with_driver` — so per-slug menu resolution is
    // exercised against more than one driver.

    use std::sync::Arc;

    use boss_engine_driver::test_support::StubDriver;
    use boss_engine_driver::{AgentDriver, Capability, CapabilitySet, DriverDescriptor, ModelMenu as DriverModelMenu};

    /// Effort vocabulary for the stub driver below. Deliberately distinct
    /// from Claude's `low/medium/high/xhigh/max` at every level, and its
    /// `Max` value (`"ultra"`) names a tier Claude's table has no word for —
    /// modelling a driver whose own reasoning ladder reaches further than
    /// Claude's (verified against codex-cli 0.145.0, whose `gpt-5.6-*`
    /// models expose six reasoning levels topping out above Boss's `Max`).
    fn stub_effort_value_for_level(level: EffortLevel) -> Option<&'static str> {
        Some(match level {
            EffortLevel::Trivial => "minimal",
            EffortLevel::Small => "low",
            EffortLevel::Medium => "medium",
            EffortLevel::Large => "high",
            EffortLevel::Max => "ultra",
        })
    }

    fn stub_default_model_for_level(_level: EffortLevel) -> &'static str {
        "stub-model"
    }

    /// The stub's two reasoning tiers are distinguishable so tests can assert
    /// the resolver consulted *this* driver's menu rather than Claude's.
    fn stub_model_for_reasoning(reasoning: ReasoningMode) -> &'static str {
        match reasoning {
            ReasoningMode::Standard => "stub-standard",
            ReasoningMode::Investigation => "stub-investigation",
        }
    }

    fn stub_prompt_addendum_for_level(_level: EffortLevel) -> Option<&'static str> {
        None
    }

    fn stub_model_requires_auto_permissions(_model: &str) -> bool {
        false
    }

    /// Distinct prefix vocabulary (`"stub-"`) so a test can assert a Claude
    /// alias like `"opus"` does NOT belong to this driver.
    fn stub_model_belongs_to_driver(model: &str) -> bool {
        model.starts_with("stub-")
    }

    fn stub_descriptor() -> DriverDescriptor {
        DriverDescriptor {
            name: "stub-codex",
            harness: "stub-codex",
            label: "Stub Codex-shaped Driver",
            binary: "stub",
            config_dir: ".stub",
            agent_rules_filename: "AGENTS.md",
            initial_prompt_filename: "initial-prompt.txt",
            model_menu: DriverModelMenu {
                resolve_model_effort: None,
                work_type_policy: None,
                engine_default: "stub-model",
                effort_value_for_level: stub_effort_value_for_level,
                default_model_for_level: stub_default_model_for_level,
                model_for_reasoning: stub_model_for_reasoning,
                review_model_for_tier: |_| "stub-model",
                design_investigation_model: Some(|_, _| "stub-tier"),
                investigation_routing: None,
                prompt_addendum_for_level: stub_prompt_addendum_for_level,
                model_requires_auto_permissions: stub_model_requires_auto_permissions,
                model_belongs_to_driver: stub_model_belongs_to_driver,
            },
        }
    }

    /// Minimal second driver, registered only in these tests, whose sole
    /// purpose is to prove `menu_for_driver` resolves per-slug. Uses the
    /// shared [`boss_engine_driver::test_support::StubDriver`] fixture
    /// instead of a second hand-rolled `AgentDriver` impl.
    fn registry_with_stub() -> DriverRegistry {
        let driver = StubDriver::new(stub_descriptor(), CapabilitySet::new([Capability::Spawn]));
        DriverRegistry::default().with_driver("stub-codex", Arc::new(driver))
    }

    /// Call-site cutover acceptance: constructing a second registered driver
    /// and dispatching a work item with `--driver <slug>` must route
    /// spawn-command construction through that driver's trait methods,
    /// not Claude's. Uses the same registry-injection path production
    /// spawn sites use (`spawn_command_in` / `DriverRegistry::require`).
    #[test]
    fn spawn_command_routes_through_registered_non_claude_driver() {
        // StubDriver::spawn_invocation emits `{descriptor.binary} --model …`,
        // deliberately distinct from Claude's command line so this assertion
        // fails closed if the call site ever hardcodes ClaudeDriver again.
        let mut descriptor = stub_descriptor();
        descriptor.name = "stub-codex";
        descriptor.binary = "stub-codex-cli";
        let registry = DriverRegistry::default().with_driver(
            "stub-codex",
            Arc::new(StubDriver::new(descriptor, CapabilitySet::new([Capability::Spawn]))),
        );

        // Resolve as production would when `tasks.driver = "stub-codex"`.
        let cfg = resolve_spawn_config_in(
            &registry,
            &SpawnResolutionInput::builder().task_driver("stub-codex").build(),
        )
        .expect("stub-codex is registered");
        assert_eq!(cfg.driver, "stub-codex");
        assert_eq!(cfg.model, "stub-model");

        let command = cfg
            .spawn_command_in(&registry, false, None)
            .expect("stub-codex is registered");
        assert_eq!(command, "stub-codex-cli --model stub-model\n");
        assert!(
            !command.starts_with("claude"),
            "non-Claude driver must not emit a Claude command line, got {command:?}",
        );

        // Claude still works on the same registry for a different slug.
        let claude_cfg = resolve_spawn_config_in(
            &registry,
            &SpawnResolutionInput::builder().task_driver("claude").build(),
        )
        .unwrap();
        let claude_cmd = claude_cfg.spawn_command_in(&registry, false, None).unwrap();
        assert!(
            claude_cmd.starts_with("python3 -I .claude/initial-prompt.py claude "),
            "claude slug still routes to ClaudeDriver, got {claude_cmd:?}",
        );
    }

    #[test]
    fn menu_for_driver_resolves_per_slug_not_hardcoded_to_claude() {
        // Two registered drivers must resolve to different menus.
        let registry = registry_with_stub();
        let claude_menu = menu_for_driver_in(&registry, "claude").unwrap();
        let stub_menu = menu_for_driver_in(&registry, "stub-codex").unwrap();

        assert_ne!(claude_menu.engine_default, stub_menu.engine_default);
        assert_ne!(
            (claude_menu.effort_value_for_level)(EffortLevel::Max),
            (stub_menu.effort_value_for_level)(EffortLevel::Max),
            "claude and stub-codex must resolve to distinct effort menus",
        );
    }

    #[test]
    fn menu_for_driver_preserves_a_drivers_own_effort_vocabulary() {
        // The stub's top-tier value ("ultra") names a tier above anything in
        // Claude's low/medium/high/xhigh/max vocabulary. A per-driver menu
        // resolution must surface it as-is, not collapse/clamp it onto
        // Claude's value set. Note this only exercises vocabulary, not
        // ladder length: `EffortLevel` has exactly five variants, so a
        // driver whose CLI exposes more than five reasoning levels (e.g.
        // codex-cli's six) is reachable only through its top five — see the
        // doc comment on `ModelMenu::effort_value_for_level`.
        let registry = registry_with_stub();
        let stub_menu = menu_for_driver_in(&registry, "stub-codex").unwrap();
        assert_eq!((stub_menu.effort_value_for_level)(EffortLevel::Max), Some("ultra"));

        let claude_menu = &boss_engine_driver::ClaudeDriver.descriptor().model_menu;
        let claude_values: Vec<Option<&str>> = [
            EffortLevel::Trivial,
            EffortLevel::Small,
            EffortLevel::Medium,
            EffortLevel::Large,
            EffortLevel::Max,
        ]
        .into_iter()
        .map(|level| (claude_menu.effort_value_for_level)(level))
        .collect();
        assert!(
            !claude_values.contains(&Some("ultra")),
            "\"ultra\" must be the stub driver's own vocabulary, not something Claude's table also produces",
        );
    }

    #[test]
    fn menu_for_driver_errors_on_unregistered_slug_instead_of_falling_back_to_claude() {
        // An unregistered slug must error rather than resolve to any
        // driver's menu.
        let err = menu_for_driver_in(&DriverRegistry::default(), "copilot").unwrap_err();
        assert_eq!(err.driver_slug, "copilot");
    }

    #[test]
    fn resolve_spawn_config_errors_on_unregistered_driver_instead_of_dispatching_on_claude() {
        let err = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Large)
                .task_driver("copilot")
                .build(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            SpawnResolutionError::UnknownDriver(UnknownDriverError {
                driver_slug: "copilot".to_owned(),
            })
        );
    }

    #[test]
    fn grok_large_and_max_resolve_to_the_supported_high_effort() {
        for level in [EffortLevel::Large, EffortLevel::Max] {
            let cfg = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .effort_level(level)
                    .task_driver("grok")
                    .build(),
            )
            .unwrap();
            assert_eq!(cfg.effort_value, Some("high"), "{level:?} must use Grok's ceiling");
        }
    }

    #[test]
    fn null_row_falls_through_to_engine_default() {
        let cfg = resolve_spawn_config(&SpawnResolutionInput::builder().build()).unwrap();
        assert_eq!(cfg.effort_level, None);
        assert_eq!(cfg.effort_value, None);
        // Falls through to Claude driver's engine_default ("opus").
        assert_eq!(
            cfg.model,
            boss_engine_driver::ClaudeDriver.descriptor().model_menu.engine_default
        );
        assert_eq!(cfg.prompt_addendum, None);
    }

    #[test]
    fn null_row_with_product_default_uses_product_default() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .product_default_model("claude-sonnet-4-6")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "claude-sonnet-4-6");
        assert_eq!(cfg.effort_value, None);
    }

    #[test]
    fn empty_product_default_does_not_satisfy_precedence_step_3() {
        let cfg = resolve_spawn_config(&SpawnResolutionInput::builder().product_default_model(" ").build()).unwrap();
        // Falls through to Claude driver's engine_default ("opus").
        assert_eq!(
            cfg.model,
            boss_engine_driver::ClaudeDriver.descriptor().model_menu.engine_default
        );
    }

    #[test]
    fn effort_level_alone_picks_level_default_model() {
        // #746: Trivial maps to Sonnet, not Haiku — only the effort
        // value stays `low`.
        let trivial = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Trivial)
                .build(),
        )
        .unwrap();
        assert_eq!(trivial.model, "sonnet");
        assert_eq!(trivial.effort_value, Some("low"));
        assert_eq!(trivial.prompt_addendum, None);

        let small =
            resolve_spawn_config(&SpawnResolutionInput::builder().effort_level(EffortLevel::Small).build()).unwrap();
        assert_eq!(small.model, "sonnet");
        assert_eq!(small.effort_value, Some("medium"));
        assert_eq!(small.prompt_addendum, None);

        let medium = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .build(),
        )
        .unwrap();
        assert_eq!(medium.model, "sonnet");
        assert_eq!(medium.effort_value, Some("high"));
        assert!(
            medium.prompt_addendum.unwrap().starts_with("Sketch"),
            "medium addendum should be the 'sketch a plan' nudge",
        );

        let large =
            resolve_spawn_config(&SpawnResolutionInput::builder().effort_level(EffortLevel::Large).build()).unwrap();
        assert_eq!(large.model, "opus");
        assert_eq!(large.effort_value, Some("xhigh"));
        assert!(large.prompt_addendum.unwrap().starts_with("Begin with"));

        let max =
            resolve_spawn_config(&SpawnResolutionInput::builder().effort_level(EffortLevel::Max).build()).unwrap();
        // The effort-level→model table tops out at Opus for every level,
        // including Max — Fable is opt-in only via an explicit
        // model_override, never a table default.
        assert_eq!(max.model, "opus");
        assert_eq!(max.effort_value, Some("max"));
        // large and max share the prompt addendum (design §Q2 table).
        assert_eq!(max.prompt_addendum, large.prompt_addendum);
    }

    #[test]
    fn no_effort_level_ever_defaults_to_haiku() {
        // Regression guard for #746 ("don't use haiku"): no effort
        // level may select Haiku as its default model. Boss must never
        // dispatch a worker on Haiku — it supports neither auto mode nor
        // --dangerously-skip-permissions on the user's work machine.
        let menu = &boss_engine_driver::ClaudeDriver.descriptor().model_menu;
        for level in [
            EffortLevel::Trivial,
            EffortLevel::Small,
            EffortLevel::Medium,
            EffortLevel::Large,
            EffortLevel::Max,
        ] {
            let model = (menu.default_model_for_level)(level);
            assert!(
                !model.to_ascii_lowercase().contains("haiku"),
                "effort level {level:?} must not default to a Haiku model, got {model:?}",
            );
        }
    }

    #[test]
    fn model_override_beats_effort_default_but_keeps_effort_value_and_addendum() {
        // Row: effort = medium, model_override = opus. Design §Q3 says
        // the override changes the model only; effort + addendum still
        // follow `effort_level`.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .model_override("opus")
                .product_default_model("claude-sonnet-4-6")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");
        assert_eq!(cfg.effort_value, Some("high"));
        assert!(cfg.prompt_addendum.unwrap().starts_with("Sketch"));
    }

    #[test]
    fn model_override_beats_product_default_when_effort_is_unset() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .model_override("claude-haiku-4-5-20251001")
                .product_default_model("claude-opus-4-7")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "claude-haiku-4-5-20251001");
        assert_eq!(cfg.effort_value, None);
        assert_eq!(cfg.prompt_addendum, None);
    }

    #[test]
    fn empty_model_override_falls_through() {
        // An empty/whitespace override is the same as "no override" —
        // the schema sibling task's `normalize_model_override` already
        // canonicalises empty → NULL on insert, but the dispatcher
        // tolerates the looser shape so a hand-edited DB row doesn't
        // produce `claude --model ""`.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Large)
                .model_override(" ")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");
    }

    #[test]
    fn null_row_invocation_matches_today_plus_explicit_model() {
        // Untagged rows fall through to the driver's engine_default (Opus for Claude).
        // Must carry --permission-mode auto (Opus) and no --effort.
        let cfg = resolve_spawn_config(&SpawnResolutionInput::builder().build()).unwrap();
        assert_eq!(
            cfg.claude_invocation(false, None),
            "python3 -I .claude/initial-prompt.py claude --model opus --disallowedTools=AskUserQuestion --permission-mode auto --autocompact 200k\n",
        );
    }

    #[test]
    fn settings_path_is_threaded_as_settings_flag_before_prompt() {
        // When a worker settings path is supplied it must appear as
        // `--settings '<path>'`, positioned before the trailing prompt
        // arg so claude parses it as a flag, and single-quoted so a
        // path with spaces survives the pane shell.
        let cfg = resolve_spawn_config(&SpawnResolutionInput::builder().build()).unwrap();
        let path = Path::new("/var/folders/ab/Tmp Dir/boss-worker-settings/mono-agent-003.json");
        let inv = cfg.claude_invocation(false, Some(path));
        assert!(
            inv.contains("--settings '/var/folders/ab/Tmp Dir/boss-worker-settings/mono-agent-003.json'"),
            "expected single-quoted --settings flag, got: {inv:?}",
        );
        let settings_at = inv.find("--settings").expect("--settings present");
        let launcher_at = inv.find("initial-prompt.py").expect("private input launcher present");
        assert!(
            settings_at > launcher_at && !inv.contains("$(cat"),
            "--settings must reach the driver without expanding the brief: {inv:?}",
        );
    }

    #[test]
    fn trivial_invocation_includes_both_flags() {
        // #746: Trivial spawns Sonnet (never Haiku) at --effort low.
        // Sonnet is non-Opus → --dangerously-skip-permissions (default/personal laptop).
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Trivial)
                .build(),
        )
        .unwrap();
        assert_eq!(
            cfg.claude_invocation(false, None),
            "python3 -I .claude/initial-prompt.py claude --model sonnet --effort low --disallowedTools=AskUserQuestion --dangerously-skip-permissions --autocompact 200k\n",
        );
    }

    #[test]
    fn medium_with_override_uses_override_model_and_medium_effort() {
        // model_override = "opus" → Opus family → --permission-mode auto.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .model_override("opus")
                .build(),
        )
        .unwrap();
        assert_eq!(
            cfg.claude_invocation(false, None),
            "python3 -I .claude/initial-prompt.py claude --model opus --effort high --disallowedTools=AskUserQuestion --permission-mode auto --autocompact 200k\n",
        );
    }

    // --- permission-mode branching ---

    #[test]
    fn opus_model_always_gets_permission_mode_auto() {
        // Opus gets --permission-mode auto regardless of non_opus_auto_mode.
        for model in ["claude-opus-4-7", "claude-opus-4-5", "opus"] {
            for non_opus_auto_mode in [false, true] {
                let cfg = SpawnConfig {
                    effort_level: None,
                    reasoning: None,
                    effort_value: None,
                    effort_source: EffortResolutionSource::DriverDefault,
                    model: model.to_owned(),
                    model_source: ModelResolutionSource::TaskOverride,
                    driver: ENGINE_DEFAULT_DRIVER.to_owned(),
                    driver_source: DriverResolutionSource::EngineDefault,
                    prompt_addendum: None,
                    experiment_arms: None,
                    matched_experiments: None,
                    investigation_routing_qualifies: None,
                };
                let inv = cfg.claude_invocation(non_opus_auto_mode, None);
                assert!(
                    inv.contains("--permission-mode auto"),
                    "Opus model {model:?} must carry --permission-mode auto, got: {inv:?}",
                );
                assert!(
                    !inv.contains("--dangerously-skip-permissions"),
                    "Opus model {model:?} must NOT carry --dangerously-skip-permissions, got: {inv:?}",
                );
            }
        }
    }

    #[test]
    fn non_opus_model_skip_mode_gets_dangerously_skip_permissions() {
        // non_opus_auto_mode=false (default/personal laptop): --dangerously-skip-permissions.
        for model in ["claude-haiku-4-5-20251001", "claude-sonnet-4-6", "claude-sonnet-4-5"] {
            let cfg = SpawnConfig {
                effort_level: None,
                reasoning: None,
                effort_value: None,
                effort_source: EffortResolutionSource::DriverDefault,
                model: model.to_owned(),
                model_source: ModelResolutionSource::TaskOverride,
                driver: ENGINE_DEFAULT_DRIVER.to_owned(),
                driver_source: DriverResolutionSource::EngineDefault,
                prompt_addendum: None,
                experiment_arms: None,
                matched_experiments: None,
                investigation_routing_qualifies: None,
            };
            let inv = cfg.claude_invocation(false, None);
            assert!(
                inv.contains("--dangerously-skip-permissions"),
                "Non-Opus model {model:?} with skip mode must carry --dangerously-skip-permissions, got: {inv:?}",
            );
            assert!(
                !inv.contains("--permission-mode"),
                "Non-Opus model {model:?} with skip mode must NOT carry --permission-mode, got: {inv:?}",
            );
        }
    }

    #[test]
    fn non_opus_model_auto_mode_gets_permission_mode_auto() {
        // non_opus_auto_mode=true (corp laptop): --permission-mode auto for Sonnet/Haiku too.
        for model in ["claude-haiku-4-5-20251001", "claude-sonnet-4-6", "claude-sonnet-4-5"] {
            let cfg = SpawnConfig {
                effort_level: None,
                reasoning: None,
                effort_value: None,
                effort_source: EffortResolutionSource::DriverDefault,
                model: model.to_owned(),
                model_source: ModelResolutionSource::TaskOverride,
                driver: ENGINE_DEFAULT_DRIVER.to_owned(),
                driver_source: DriverResolutionSource::EngineDefault,
                prompt_addendum: None,
                experiment_arms: None,
                matched_experiments: None,
                investigation_routing_qualifies: None,
            };
            let inv = cfg.claude_invocation(true, None);
            assert!(
                inv.contains("--permission-mode auto"),
                "Non-Opus model {model:?} with auto mode must carry --permission-mode auto, got: {inv:?}",
            );
            assert!(
                !inv.contains("--dangerously-skip-permissions"),
                "Non-Opus model {model:?} with auto mode must NOT carry --dangerously-skip-permissions, got: {inv:?}",
            );
        }
    }

    #[test]
    fn model_is_opus_recognises_all_opus_variants() {
        assert!(model_is_opus("claude-opus-4-7"));
        assert!(model_is_opus("claude-opus-4-5"));
        assert!(model_is_opus("opus"));
        assert!(model_is_opus("OPUS"));
        assert!(model_is_opus("Claude-Opus-4-7"));
    }

    #[test]
    fn model_is_opus_rejects_non_opus_models() {
        assert!(!model_is_opus("claude-haiku-4-5-20251001"));
        assert!(!model_is_opus("claude-sonnet-4-6"));
        assert!(!model_is_opus("haiku"));
        assert!(!model_is_opus("sonnet"));
        assert!(!model_is_opus(""));
    }

    #[test]
    fn model_is_fable_recognises_fable_variants() {
        assert!(model_is_fable("claude-fable-5"));
        assert!(model_is_fable("CLAUDE-FABLE-5"));
        assert!(model_is_fable("fable"));
    }

    #[test]
    fn model_is_fable_rejects_non_fable_models() {
        assert!(!model_is_fable("claude-opus-4-8"));
        assert!(!model_is_fable("claude-sonnet-4-6"));
        assert!(!model_is_fable("opus"));
        assert!(!model_is_fable(""));
    }

    #[test]
    fn fable_model_gets_permission_mode_auto() {
        // Fable is the highest tier — like Opus it must use --permission-mode auto.
        for model in ["claude-fable-5", "fable"] {
            for non_opus_auto_mode in [false, true] {
                let cfg = SpawnConfig {
                    effort_level: None,
                    reasoning: None,
                    effort_value: None,
                    effort_source: EffortResolutionSource::DriverDefault,
                    model: model.to_owned(),
                    model_source: ModelResolutionSource::TaskOverride,
                    driver: "claude".to_owned(),
                    driver_source: DriverResolutionSource::EngineDefault,
                    prompt_addendum: None,
                    experiment_arms: None,
                    matched_experiments: None,
                    investigation_routing_qualifies: None,
                };
                let inv = cfg.claude_invocation(non_opus_auto_mode, None);
                assert!(
                    inv.contains("--permission-mode auto"),
                    "Fable model {model:?} must carry --permission-mode auto, got: {inv:?}",
                );
                assert!(
                    !inv.contains("--dangerously-skip-permissions"),
                    "Fable model {model:?} must NOT carry --dangerously-skip-permissions, got: {inv:?}",
                );
            }
        }
    }

    #[test]
    fn max_effort_dispatches_on_opus() {
        // The effort-level→model table tops out at Opus for every level,
        // including Max. Fable is still reachable, but only via an explicit
        // model_override.
        let cfg =
            resolve_spawn_config(&SpawnResolutionInput::builder().effort_level(EffortLevel::Max).build()).unwrap();
        assert_eq!(cfg.model, "opus");
        assert_eq!(cfg.effort_value, Some("max"));
        let inv = cfg.claude_invocation(false, None);
        assert!(inv.contains("--model opus"), "Max effort must use opus, got: {inv:?}",);
        assert!(
            inv.contains("--permission-mode auto"),
            "Opus (max effort) must use --permission-mode auto, got: {inv:?}",
        );
    }

    #[test]
    fn effort_is_hand_set_detects_tag_presence_and_absence() {
        assert!(effort_is_hand_set("plain human-typed description", None));
        assert!(effort_is_hand_set("", None));
        assert!(!effort_is_hand_set(
            "Do the thing.\n\n[effort-classification] level=`small` matched-rule=`rule 5` reasons=\"x\"",
            None
        ));
        // Structured provenance wins over a bare description.
        assert!(!effort_is_hand_set("plain", Some("rule 3 (multi-subsystem)")));
        // Empty matched_rule is treated as absent.
        assert!(effort_is_hand_set("plain", Some("")));
    }

    #[test]
    fn parse_effort_classification_line_extracts_rule_and_reasons() {
        let p = parse_effort_classification_line(
            "[effort-classification] level=`medium` matched-rule=`rule 3 (multi-subsystem)` reasons=\"names engine + protocol\"",
        )
        .unwrap();
        assert_eq!(p.matched_rule.as_deref(), Some("rule 3 (multi-subsystem)"));
        assert_eq!(p.reasons.as_deref(), Some("names engine + protocol"));
        assert!(parse_effort_classification_line("not an audit line").is_none());
    }

    #[test]
    fn strip_and_resolve_lift_tag_out_of_description() {
        let raw = "Do the thing.\n\n[effort-classification] level=`small` matched-rule=`rule 5` reasons=\"x\"";
        let (clean, parsed) = strip_effort_classification_from_description(raw);
        assert_eq!(clean, "Do the thing.");
        assert_eq!(parsed.unwrap().matched_rule.as_deref(), Some("rule 5"));

        let (clean, rule, reasons) = resolve_effort_provenance_for_create(raw.to_owned(), None, None);
        assert_eq!(clean, "Do the thing.");
        assert_eq!(rule.as_deref(), Some("rule 5"));
        assert_eq!(reasons.as_deref(), Some("x"));

        // Explicit flags win and the tag is still stripped.
        let (clean, rule, reasons) =
            resolve_effort_provenance_for_create(raw.to_owned(), Some("rule 3".into()), Some("explicit".into()));
        assert_eq!(clean, "Do the thing.");
        assert_eq!(rule.as_deref(), Some("rule 3"));
        assert_eq!(reasons.as_deref(), Some("explicit"));
    }

    #[test]
    fn max_effort_with_explicit_fable_override_dispatches_on_fable() {
        // The hand-set, per-row opt-in: an explicit model_override is the
        // only way a spawn resolves to Fable now (precedence step 1, ahead
        // of the effort-level default).
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Max)
                .model_override("fable")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "fable");
        let inv = cfg.claude_invocation(false, None);
        assert!(
            inv.contains("--model fable"),
            "explicit override must use fable, got: {inv:?}",
        );
        assert!(
            inv.contains("--permission-mode auto"),
            "Fable must use --permission-mode auto, got: {inv:?}",
        );
    }

    #[test]
    fn marker_matches_text_is_case_insensitive_whole_word() {
        assert!(marker_matches_text("rename", "Rename the auth middleware"));
        assert!(marker_matches_text("rename", "RENAME everything"));
        assert!(marker_matches_text("rename", "fix typo: rename, then commit"));
        // Whole-word boundary: 'prerender' does not contain 'rename'.
        assert!(!marker_matches_text("rename", "prerender the static pages"));
        // Hyphenated markers from §Q4 stay intact.
        assert!(marker_matches_text("end-to-end", "Instrument end-to-end traces"));
        assert!(marker_matches_text("re-export", "re-export the public types"));
        // Multi-word markers.
        assert!(marker_matches_text("root cause", "Diagnose the root cause"));
        // Avoid sub-word collisions in the cursor / precursor case.
        assert!(marker_matches_text("cursor", "fix cursor flicker"));
        assert!(!marker_matches_text("cursor", "the precursor design"));
        // Empty haystack / needle.
        assert!(!marker_matches_text("", "anything"));
        assert!(!marker_matches_text("rename", ""));
    }

    #[test]
    fn marker_matches_text_rescans_past_a_failed_boundary_occurrence() {
        // The `start = abs + 1` continuation: the marker first appears
        // INSIDE a larger word (boundary check fails) and then again as a
        // standalone word later in the text. The standalone occurrence must
        // still match — the loop must not bail after the first embedded hit.
        assert!(marker_matches_text("cursor", "the precursor and the cursor"));
        // Symmetric case: standalone first, embedded second — the early
        // standalone match short-circuits and returns true.
        assert!(marker_matches_text("cursor", "the cursor and the precursor"));
        // Two embedded occurrences and no standalone → no match, even though
        // the marker substring appears twice.
        assert!(!marker_matches_text("cursor", "precursor and recursor"));
    }

    #[test]
    fn marker_matches_text_treats_underscore_as_inside_word() {
        // Underscore is an inside-word char, so a marker glued to text by an
        // underscore is NOT a whole-word match on either side.
        assert!(!marker_matches_text("rename", "rename_auth middleware"));
        assert!(!marker_matches_text("rename", "auth_rename middleware"));
        // Digits are inside-word too: `cursor2` / `2cursor` do not match.
        assert!(!marker_matches_text("cursor", "cursor2 flicker"));
        assert!(!marker_matches_text("cursor", "fix 2cursor flicker"));
    }

    #[test]
    fn marker_matches_text_treats_dash_and_punctuation_as_boundaries() {
        // Dash is a boundary: `root-cause` is a whole-word hit for `cause`,
        // and a marker abutting a dash on either side still matches. This
        // pins the intended contract (implementation-side) rather than the
        // stale doc claim that `-` is inside-a-word.
        assert!(marker_matches_text("cause", "root-cause analysis"));
        assert!(marker_matches_text("cursor", "cursor-blink flicker"));
        // Period, comma, and parentheses are boundaries too.
        assert!(marker_matches_text("cursor", "fix cursor. done"));
        assert!(marker_matches_text("cursor", "fix (cursor) flicker"));
        assert!(marker_matches_text("cursor", "flicker(cursor)"));
    }

    #[test]
    fn marker_matches_text_length_and_empty_guards() {
        // Early-return length guard: text strictly shorter than the marker
        // can never contain it, so the scan is skipped.
        assert!(!marker_matches_text("investigate", "audit"));
        assert!(!marker_matches_text("rename", "hi"));
        // Equal length is not short-circuited — an exact match still holds.
        assert!(marker_matches_text("rename", "rename"));
        // Empty marker never matches, even against empty text.
        assert!(!marker_matches_text("", ""));
        assert!(!marker_matches_text("", "rename"));
        // Empty text never matches a non-empty marker.
        assert!(!marker_matches_text("rename", ""));
    }

    #[test]
    fn original_level_for_marker_partitions_q4_corpus() {
        assert_eq!(original_level_for_marker("investigate"), Some(EffortLevel::Large));
        assert_eq!(original_level_for_marker("end-to-end"), Some(EffortLevel::Large));
        assert_eq!(original_level_for_marker("engine"), Some(EffortLevel::Medium));
        assert_eq!(original_level_for_marker("RENAME"), Some(EffortLevel::Trivial));
        // Stale-marker safety net.
        assert_eq!(original_level_for_marker("not-a-marker"), None);
    }

    #[test]
    fn all_markers_covers_every_q4_rule() {
        let total = INVESTIGATE_MARKERS.len() + MULTI_SUBSYSTEM_HINTS.len() + MECHANICAL_EDIT_MARKERS.len();
        assert_eq!(all_markers().count(), total);
    }

    // --- per-pool model override (automated-reviewer design §5) ---

    #[test]
    fn pool_override_beats_effort_default_but_yields_to_task_override() {
        // Review pool sets pool_model_override = Strong. A low-effort
        // row (Sonnet by default) in the review pool should still get Opus from
        // the pool override, but a task-level model_override still wins.

        // Pool override beats effort default (Small → Sonnet normally, Opus via pool).
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Small)
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");
        assert_eq!(cfg.effort_value, Some("medium"));

        // Task model_override beats pool override.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Small)
                .model_override("sonnet")
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "sonnet");
        assert_eq!(cfg.effort_value, Some("medium"));
    }

    #[test]
    fn pool_override_beats_product_default_and_engine_default() {
        // Pool override beats product default_model.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .pool_model_override(PoolModelTier::Strong)
                .product_default_model("claude-sonnet-4-6")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");

        // Pool override beats engine default.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");
    }

    #[test]
    fn pool_override_resolves_against_the_selected_drivers_menu_not_claudes() {
        // Regression guard: the review-pool override used to be a
        // hardcoded `"opus"` string applied before the driver's menu was
        // consulted, so a codex-driver reviewer got a literal `"opus"` its
        // CLI rejected with an HTTP 400 before emitting a token. The override
        // must resolve through the *resolved driver's* strong tier instead —
        // a Claude row still lands on Opus, a Codex row lands on Codex's own
        // strong-tier model (`gpt-6-astra`), never on Claude's alias.
        let claude_cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("claude")
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(claude_cfg.model, "opus");

        let codex_cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(
            codex_cfg.model, "gpt-6-astra",
            "codex pool override must resolve to codex's own strong-tier model, not a Claude alias"
        );
        assert_ne!(codex_cfg.model, "opus");
    }

    #[test]
    fn pool_override_does_not_change_effort_or_addendum() {
        // Pool override changes the model only; effort + addendum still follow
        // effort_level (mirrors the task-level model_override rule in §Q3).
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");
        assert_eq!(cfg.effort_value, Some("high"));
        assert!(cfg.prompt_addendum.unwrap().starts_with("Sketch"));
    }

    // --- dedicated design/investigation tier ---

    #[test]
    fn codex_standard_and_investigation_both_select_astra() {
        // Both reasoning modes resolve to astra; Small still maps effort
        // to medium for both Standard and Investigation.
        let standard = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .reasoning(ReasoningMode::Standard)
                .effort_level(EffortLevel::Small)
                .build(),
        )
        .unwrap();
        assert_eq!(standard.model, "gpt-6-astra");
        assert_eq!(standard.model_source, ModelResolutionSource::Reasoning);
        assert_eq!(standard.effort_value, Some("medium"));

        let investigation = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .kind(&TaskKind::Chore)
                .reasoning(ReasoningMode::Investigation)
                .effort_level(EffortLevel::Small)
                .build(),
        )
        .unwrap();
        assert_eq!(investigation.model, "gpt-6-astra");
        assert_eq!(
            investigation.model_source,
            ModelResolutionSource::DesignInvestigationTier
        );
        assert_eq!(investigation.effort_value, Some("medium"));
    }

    #[test]
    fn design_and_investigation_tier_use_fable_or_astra_with_mapped_effort() {
        for (driver, expected_model) in [("claude", "fable"), ("codex", "gpt-6-astra")] {
            for (kind, reasoning) in [
                (TaskKind::Design, ReasoningMode::Standard),
                (TaskKind::Chore, ReasoningMode::Investigation),
            ] {
                for (level, expected_effort) in [
                    (None, None),
                    (Some(EffortLevel::Trivial), Some("low")),
                    (Some(EffortLevel::Small), Some("medium")),
                    (Some(EffortLevel::Medium), Some("high")),
                    (Some(EffortLevel::Large), Some("xhigh")),
                    (Some(EffortLevel::Max), Some("max")),
                ] {
                    let cfg = resolve_spawn_config(
                        &SpawnResolutionInput::builder()
                            .allocated_driver(driver)
                            .maybe_effort_level(level)
                            .kind(&kind)
                            .reasoning(reasoning)
                            .build(),
                    )
                    .unwrap();
                    let expected_model = if driver == "claude"
                        && reasoning == ReasoningMode::Investigation
                        && matches!(
                            level,
                            Some(EffortLevel::Trivial | EffortLevel::Small | EffortLevel::Medium)
                        ) {
                        "opus"
                    } else {
                        expected_model
                    };
                    assert_eq!(cfg.model, expected_model, "{driver} {kind:?} {reasoning:?}");
                    assert_eq!(cfg.effort_value, expected_effort);
                    assert_eq!(cfg.model_source, ModelResolutionSource::DesignInvestigationTier);
                }
            }
        }
    }

    #[test]
    fn standard_pool_tier_is_the_cheap_tier_on_every_driver_whatever_the_row_says() {
        // Progression asks for the standard tier. An investigation row at
        // `large` effort, and a design row, would otherwise reach each
        // driver's design/investigation tier (Fable on Claude).
        let registry = DriverRegistry::default();
        for slug in registry.slugs() {
            let menu = registry.get(slug).unwrap().descriptor().model_menu;
            let cheap = (menu.model_for_reasoning)(ReasoningMode::Standard);
            for (kind, reasoning) in [
                (TaskKind::Chore, ReasoningMode::Investigation),
                (TaskKind::Design, ReasoningMode::Standard),
                (TaskKind::Investigation, ReasoningMode::Investigation),
            ] {
                let cfg = resolve_spawn_config(
                    &SpawnResolutionInput::builder()
                        .task_driver(slug)
                        .kind(&kind)
                        .reasoning(reasoning)
                        .effort_level(EffortLevel::Large)
                        .pool_model_override(PoolModelTier::Standard)
                        .build(),
                )
                .unwrap();
                assert_eq!(cfg.driver, slug);
                // Some drivers (agy) fold the effort level into the model slug as a
                // suffix of the same model; the tier is what must match.
                assert!(
                    cfg.model.starts_with(cheap),
                    "{slug} {kind:?} {reasoning:?}: {}",
                    cfg.model
                );
                assert_eq!(cfg.model_source, ModelResolutionSource::PoolStandardTier);
                assert!(!model_is_fable(&cfg.model));
            }
        }
        let claude = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("claude")
                .reasoning(ReasoningMode::Investigation)
                .effort_level(EffortLevel::Large)
                .pool_model_override(PoolModelTier::Standard)
                .build(),
        )
        .unwrap();
        assert_eq!(claude.model, "sonnet");
    }

    #[test]
    fn automation_triage_defaults_pick_the_cheap_tier_on_every_driver() {
        let registry = DriverRegistry::default();
        let (effort, reasoning) = automation_triage_model_defaults();
        assert_eq!(effort, EffortLevel::Small);
        assert_eq!(reasoning, ReasoningMode::Standard);
        for slug in registry.slugs() {
            let menu = registry.get(slug).unwrap().descriptor().model_menu;
            let cheap = menu
                .work_type_policy
                .and_then(|policy| policy.execution_model(Some(&ExecutionKind::AutomationTriage), None))
                .unwrap_or_else(|| (menu.model_for_reasoning)(ReasoningMode::Standard));
            let cfg = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .execution_kind(&ExecutionKind::AutomationTriage)
                    .allocated_driver(slug)
                    .effort_level(effort)
                    .reasoning(reasoning)
                    .build(),
            )
            .unwrap();
            assert_eq!(cfg.driver, slug, "{slug} must keep the allocated driver");
            assert!(
                cfg.model == cheap || cfg.model.starts_with(cheap),
                "{slug}: {} should be the cheap tier ({cheap})",
                cfg.model
            );
        }
    }

    #[test]
    fn design_xhigh_override_yields_to_review_pool_policy() {
        for (driver, tier_model, pool_model) in [("claude", "fable", "opus"), ("codex", "gpt-6-astra", "gpt-6-astra")] {
            // The review pool selects Strong, which must keep the ordinary effort mapping.
            for pool in [None, Some(PoolModelTier::Strong)] {
                let cfg = resolve_spawn_config(
                    &SpawnResolutionInput::builder()
                        .task_driver(driver)
                        .kind(&TaskKind::Design)
                        .effort_level(EffortLevel::Max)
                        .design_reasoning_effort_xhigh(true)
                        .maybe_pool_model_override(pool)
                        .build(),
                )
                .unwrap();
                assert_eq!(cfg.model, if pool.is_some() { pool_model } else { tier_model });
                assert_eq!(cfg.effort_value, Some(if pool.is_some() { "max" } else { "xhigh" }));
            }
        }
    }

    #[test]
    fn design_only_xhigh_is_explicit_and_postmortems_stay_ordinary() {
        let design = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .kind(&TaskKind::Design)
                .design_reasoning_effort_xhigh(true)
                .build(),
        )
        .unwrap();
        assert_eq!(design.model, "fable");
        assert_eq!(design.effort_value, Some("xhigh"));

        let postmortem = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .kind(&TaskKind::DesignPostmortem)
                .reasoning(ReasoningMode::Investigation)
                .design_reasoning_effort_xhigh(true)
                .build(),
        )
        .unwrap();
        assert_eq!(postmortem.model, "opus");
        assert_eq!(postmortem.effort_value, Some("high"));
        assert_ne!(postmortem.model_source, ModelResolutionSource::DesignInvestigationTier);
    }

    #[test]
    fn tier_rejects_ineligible_traffic_allocation_without_choosing_an_unchecked_driver() {
        let err = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .allocated_driver("grok")
                .kind(&TaskKind::Design)
                .build(),
        )
        .unwrap_err();
        assert!(
            matches!(err, SpawnResolutionError::IneligibleDesignInvestigationDriver { driver } if driver == "grok")
        );
    }

    #[test]
    fn explicit_model_override_wins_over_the_design_investigation_tier() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .model_override("sonnet")
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "sonnet");
        assert_eq!(cfg.model_source, ModelResolutionSource::TaskOverride);
    }

    #[test]
    fn incompatible_task_model_override_fails_during_resolution() {
        let input = SpawnResolutionInput::builder()
            .task_driver("codex")
            .model_override("opus")
            .build();
        let err = resolve_spawn_config(&input).unwrap_err();
        assert!(
            matches!(
                err,
                SpawnResolutionError::IncompatibleModel {
                    ref driver,
                    ref model,
                    ..
                } if driver == "codex" && model == "opus"
            ),
            "expected an incompatible codex/opus resolution error, got {err:?}",
        );
    }

    #[test]
    fn incompatible_allocated_driver_fails_without_choosing_an_unchecked_driver() {
        let err = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .allocated_driver("codex")
                .model_override("opus")
                .build(),
        )
        .unwrap_err();
        assert!(
            matches!(err, SpawnResolutionError::IncompatibleModel { driver_source: DriverResolutionSource::TrafficAllocation, driver, model, .. } if driver == "codex" && model == "opus")
        );
    }

    #[test]
    fn incompatible_product_model_default_yields_to_the_selected_driver() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .product_default_model("opus")
                .build(),
        )
        .unwrap();
        let registry = DriverRegistry::default();
        let codex = registry.get("codex").expect("codex is registered");
        assert!((codex.descriptor().model_menu.model_belongs_to_driver)(&cfg.model));
        assert_eq!(
            cfg.model_source,
            ModelResolutionSource::DriverDefaultAfterProductDefaultMismatch,
        );
    }

    #[test]
    fn tier_row_with_grok_product_default_resolves_engine_default() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .product_default_driver("grok")
                .build(),
        )
        .expect("an ineligible product default must yield rather than wedge a design row");

        assert_eq!(cfg.driver, ENGINE_DEFAULT_DRIVER);
        assert_eq!(cfg.driver_source, DriverResolutionSource::EngineDefault);
        assert_eq!(cfg.model_source, ModelResolutionSource::DesignInvestigationTier);
    }

    #[test]
    fn every_driver_relative_model_source_preserves_compatibility() {
        let registry = DriverRegistry::default();
        for driver_slug in registry.slugs() {
            let driver = registry.get(driver_slug).expect("registry slug resolves");
            let menu = driver.descriptor().model_menu;
            let inputs = [
                SpawnResolutionInput::builder().task_driver(driver_slug).build(),
                SpawnResolutionInput::builder()
                    .task_driver(driver_slug)
                    .pool_model_override(PoolModelTier::Strong)
                    .build(),
                SpawnResolutionInput::builder()
                    .task_driver(driver_slug)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
                SpawnResolutionInput::builder()
                    .task_driver(driver_slug)
                    .kind(&TaskKind::DesignPostmortem)
                    .build(),
                SpawnResolutionInput::builder()
                    .task_driver(driver_slug)
                    .effort_level(EffortLevel::Medium)
                    .build(),
                SpawnResolutionInput::builder()
                    .task_driver(driver_slug)
                    .model_override(menu.engine_default)
                    .build(),
                SpawnResolutionInput::builder()
                    .task_driver(driver_slug)
                    .product_default_model("model-from-another-driver")
                    .build(),
            ];
            for input in inputs {
                let cfg = resolve_spawn_config_in(&registry, &input).unwrap();
                assert!(
                    (menu.model_belongs_to_driver)(&cfg.model),
                    "source {:?} resolved incompatible pair {driver_slug}/{:?}",
                    cfg.model_source,
                    cfg.model,
                );
            }
            let investigation = SpawnResolutionInput::builder()
                .task_driver(driver_slug)
                .reasoning(ReasoningMode::Investigation)
                .build();
            if menu.design_investigation_model.is_none() {
                assert!(matches!(
                    resolve_spawn_config_in(&registry, &investigation),
                    Err(SpawnResolutionError::IneligibleDesignInvestigationDriver { .. })
                ));
            } else {
                let cfg = resolve_spawn_config_in(&registry, &investigation).unwrap();
                assert!((menu.model_belongs_to_driver)(&cfg.model));
            }
        }
    }

    #[test]
    fn non_design_family_kind_is_unaffected_by_the_floor() {
        // Regression guard: a non-design kind (e.g. a plain Chore) at medium
        // must still resolve to Sonnet from the effort table — the floor is
        // scoped to the design family only.
        for kind in [TaskKind::Chore, TaskKind::Task, TaskKind::Revision, TaskKind::Followup] {
            let cfg = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .effort_level(EffortLevel::Medium)
                    .kind(&kind)
                    .build(),
            )
            .unwrap();
            assert_eq!(
                cfg.model, "sonnet",
                "kind {kind:?} at medium must still resolve to sonnet"
            );
        }
    }

    #[test]
    fn explicit_model_override_beats_the_design_family_floor() {
        // Per the PR's stated precedence: an explicit tasks.model_override
        // is the sanctioned escape hatch and still wins over the kind floor,
        // even when it names a lower tier than Opus.
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .model_override("sonnet")
                .kind(&TaskKind::DesignPostmortem)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "sonnet");
    }

    #[test]
    fn design_investigation_tier_beats_product_default_model() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Trivial)
                .product_default_model("claude-sonnet-4-6")
                .kind(&TaskKind::Design)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "fable");
    }

    #[test]
    fn design_investigation_tier_excludes_postmortems_structurally() {
        assert!(is_design_or_investigation_tier(
            Some(&TaskKind::Design),
            Some(ReasoningMode::Standard)
        ));
        assert!(is_design_or_investigation_tier(
            Some(&TaskKind::Chore),
            Some(ReasoningMode::Investigation)
        ));
        assert!(!is_design_or_investigation_tier(
            Some(&TaskKind::DesignPostmortem),
            Some(ReasoningMode::Investigation),
        ));
        assert!(!is_design_or_investigation_tier(
            Some(&TaskKind::Chore),
            Some(ReasoningMode::Standard)
        ));
    }

    // --- reasoning: the capability lever, independent of effort ---

    #[test]
    fn agy_spawn_model_and_effort_agree() {
        let mut cases = Vec::new();
        for reasoning in [ReasoningMode::Standard, ReasoningMode::Investigation] {
            for (level, rung) in [
                (EffortLevel::Trivial, "low"),
                (EffortLevel::Small, "medium"),
                (EffortLevel::Medium, "high"),
                (EffortLevel::Large, "xhigh"),
                (EffortLevel::Max, "xhigh"),
            ] {
                let family = match reasoning {
                    ReasoningMode::Investigation => "gemini-4-carbon",
                    ReasoningMode::Standard if matches!(level, EffortLevel::Trivial | EffortLevel::Small) => {
                        "gemini-4-hydrogen"
                    }
                    ReasoningMode::Standard => "gemini-4-neon",
                };
                let rung = if rung == "xhigh" && family == "gemini-4-carbon" {
                    "high"
                } else {
                    rung
                };
                cases.push((reasoning, Some(level), None, false, format!("{family}-{rung}"), rung));
            }
        }
        cases.extend([
            (
                ReasoningMode::Standard,
                None,
                Some("gemini-4-hydrogen"),
                false,
                "gemini-4-hydrogen-medium".into(),
                "medium",
            ),
            (
                ReasoningMode::Investigation,
                None,
                Some("gemini-4-carbon"),
                false,
                "gemini-4-carbon-medium".into(),
                "medium",
            ),
            (
                ReasoningMode::Standard,
                Some(EffortLevel::Large),
                Some("gemini-4-carbon-low"),
                false,
                "gemini-4-carbon-low".into(),
                "low",
            ),
            (
                ReasoningMode::Investigation,
                Some(EffortLevel::Small),
                Some("gemini-4-carbon"),
                true,
                "gemini-4-carbon-high".into(),
                "high",
            ),
        ]);
        for (reasoning, level, model, design, expected_model, expected_effort) in cases {
            let cfg = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .task_driver("agy")
                    .maybe_effort_level(level)
                    .maybe_model_override(model)
                    .kind(if design { &TaskKind::Design } else { &TaskKind::Chore })
                    .reasoning(reasoning)
                    .design_reasoning_effort_xhigh(design)
                    .build(),
            )
            .unwrap();
            assert_eq!(
                (cfg.model.as_str(), cfg.effort_value),
                (expected_model.as_str(), Some(expected_effort)),
                "{reasoning:?} {level:?} pin={model:?} design={design}"
            );
        }
    }

    #[test]
    fn investigation_reasoning_uses_effort_aware_model_with_mapped_effort() {
        // The headline requirement: a `small` or `medium` row must be able to
        // dispatch to Opus WITHOUT changing its effort level. Before the
        // `reasoning` column, the only way to reach Opus on one of these rows
        // was to inflate `effort_level` to `large` — which lies about the size
        // and distorts scheduling, timeouts, and effort-based reporting.
        for level in [
            EffortLevel::Trivial,
            EffortLevel::Small,
            EffortLevel::Medium,
            EffortLevel::Large,
            EffortLevel::Max,
        ] {
            let cfg = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .effort_level(level)
                    .kind(&TaskKind::Chore)
                    .reasoning(ReasoningMode::Investigation)
                    .build(),
            )
            .unwrap();
            assert_eq!(
                cfg.model,
                if matches!(level, EffortLevel::Large | EffortLevel::Max) {
                    "fable"
                } else {
                    "opus"
                },
                "investigation reasoning at effort {level:?}"
            );
            let menu = menu_for_driver_in(&DriverRegistry::default(), "claude").unwrap();
            assert_eq!(cfg.effort_value, (menu.effort_value_for_level)(level));
        }
    }

    #[test]
    fn standard_reasoning_stays_on_sonnet_at_every_effort_level() {
        // The mirror requirement: a `large` row that is genuinely a big but
        // well-specified mechanical change must be able to dispatch to Sonnet.
        // Note `Large` and `Max` here — the legacy effort table sends both to
        // Opus, and an explicit `standard` classification overrides that.
        for level in [
            EffortLevel::Trivial,
            EffortLevel::Small,
            EffortLevel::Medium,
            EffortLevel::Large,
            EffortLevel::Max,
        ] {
            let cfg = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .effort_level(level)
                    .kind(&TaskKind::Chore)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
            )
            .unwrap();
            assert_eq!(
                cfg.model, "sonnet",
                "standard reasoning at effort {level:?} must stay on sonnet"
            );
        }
    }

    #[test]
    fn investigation_reasoning_uses_the_strong_tier_and_mapped_effort() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Small)
                .kind(&TaskKind::Chore)
                .reasoning(ReasoningMode::Investigation)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "opus");
        assert_eq!(cfg.effort_value, Some("medium"));
        assert_eq!(
            cfg.prompt_addendum, None,
            "small has no addendum, reasoning must not add one"
        );
        assert_eq!(cfg.effort_level, Some(EffortLevel::Small), "size signal is untouched");
        assert_eq!(cfg.reasoning, Some(ReasoningMode::Investigation));
    }

    #[test]
    fn unclassified_row_keeps_its_pre_reasoning_behaviour() {
        // `reasoning = None` is the "never classified" state carried by every
        // row that predates the column. Those must resolve EXACTLY as they did
        // before, or landing this change silently re-models work in flight.
        let medium = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .kind(&TaskKind::Chore)
                .build(),
        )
        .unwrap();
        assert_eq!(medium.model, "sonnet", "legacy effort table still decides");

        let large = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Large)
                .kind(&TaskKind::Chore)
                .build(),
        )
        .unwrap();
        assert_eq!(large.model, "opus", "legacy effort table still decides");

        // An unclassified design still receives the dedicated design tier.
        let design = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Trivial)
                .kind(&TaskKind::Design)
                .build(),
        )
        .unwrap();
        assert_eq!(design.model, "fable", "design policy still applies");
    }

    #[test]
    fn model_override_and_pool_override_both_beat_reasoning() {
        // Precedence steps 1 and 2 stay above the capability lever: an
        // operator naming a model for one row, and the reviewer/automation
        // pools pinning their agents, are both more specific than a policy
        // about what kind of work this is.
        let row_override = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Small)
                .model_override("fable")
                .kind(&TaskKind::Chore)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
        assert_eq!(row_override.model, "fable");

        let pool_override = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Large)
                .pool_model_override(PoolModelTier::Strong)
                .kind(&TaskKind::Chore)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
        assert_eq!(pool_override.model, "opus");
    }

    #[test]
    fn design_tier_beats_standard_reasoning_and_product_default() {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .kind(&TaskKind::Design)
                .reasoning(ReasoningMode::Standard)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "fable");

        // And it sits above `products.default_model` (step 6) too.
        let with_product_default = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .product_default_model("claude-sonnet-4-6")
                .kind(&TaskKind::Chore)
                .reasoning(ReasoningMode::Investigation)
                .build(),
        )
        .unwrap();
        assert_eq!(with_product_default.model, "fable");
    }

    #[test]
    fn reasoning_resolves_against_the_selected_drivers_menu_not_claudes() {
        // The capability tiers are per-driver data, same as the effort table:
        // resolving a non-Claude row's reasoning must not hand back Claude
        // model slugs its CLI would reject.
        let registry = registry_with_stub();
        let input = SpawnResolutionInput::builder()
            .effort_level(EffortLevel::Medium)
            .task_driver("stub-codex")
            .reasoning(ReasoningMode::Standard)
            .build();
        let cfg = resolve_spawn_config_in(&registry, &input).unwrap();
        assert_eq!(cfg.model, "stub-standard");
        assert_eq!(cfg.effort_source, EffortResolutionSource::EffortLevel);
    }

    #[test]
    fn effort_resolution_source_covers_precedence_driver_default_and_no_effort_knob() {
        // EffortLevel mapping
        let mapped = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .effort_level(EffortLevel::Medium)
                .build(),
        )
        .unwrap();
        assert_eq!(mapped.effort_value, Some("high"));
        assert_eq!(mapped.effort_source, EffortResolutionSource::EffortLevel);
        assert_eq!(mapped.persisted_effort_value(), Some("high"));

        // Explicit design xhigh override
        let design_xhigh = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .effort_level(EffortLevel::Medium)
                .design_reasoning_effort_xhigh(true)
                .build(),
        )
        .unwrap();
        assert_eq!(design_xhigh.effort_value, Some("xhigh"));
        assert_eq!(design_xhigh.effort_source, EffortResolutionSource::DesignXhighOverride);
        assert_eq!(design_xhigh.persisted_effort_value(), Some("xhigh"));

        // Investigation routing step-down
        let routed = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .effort_level(EffortLevel::Large)
                .investigation_routing(true)
                .build(),
        )
        .unwrap();
        assert_eq!(routed.effort_value, Some("high"));
        assert_eq!(routed.effort_source, EffortResolutionSource::InvestigationRouting);
        assert_eq!(routed.persisted_effort_value(), Some("high"));

        // DriverDefault when driver supports effort knob and no effort_level was supplied
        let driver_default = resolve_spawn_config(&SpawnResolutionInput::default()).unwrap();
        assert_eq!(driver_default.effort_value, None);
        assert_eq!(driver_default.effort_source, EffortResolutionSource::DriverDefault);
        assert_eq!(driver_default.persisted_effort_value(), Some("default"));

        // Kiro amazon-ergo has no effort knob even when effort_level is set
        let kiro_ergo = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("kiro")
                .reasoning(ReasoningMode::Standard)
                .effort_level(EffortLevel::Large)
                .build(),
        )
        .unwrap();
        assert_eq!(kiro_ergo.model, "amazon-ergo");
        assert_eq!(kiro_ergo.effort_value, None);
        assert_eq!(kiro_ergo.effort_source, EffortResolutionSource::NoEffortKnob);
        assert_eq!(kiro_ergo.persisted_effort_value(), None);

        // Kiro claude-sonnet-5.5 supports effort: None effort_level -> DriverDefault
        let kiro_sonnet_default = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("kiro")
                .model_override("claude-sonnet-5.5")
                .build(),
        )
        .unwrap();
        assert_eq!(kiro_sonnet_default.effort_value, None);
        assert_eq!(kiro_sonnet_default.effort_source, EffortResolutionSource::DriverDefault);
        assert_eq!(kiro_sonnet_default.persisted_effort_value(), Some("default"));

        // Stub driver whose effort_value_for_level always returns None -> NoEffortKnob
        fn no_effort(_level: EffortLevel) -> Option<&'static str> {
            None
        }
        let mut no_effort_desc = stub_descriptor();
        no_effort_desc.name = "stub-no-effort";
        no_effort_desc.harness = "stub-no-effort";
        no_effort_desc.model_menu.effort_value_for_level = no_effort;
        let no_effort_driver = StubDriver::new(no_effort_desc, CapabilitySet::new([Capability::Spawn]));
        let registry = DriverRegistry::default().with_driver("stub-no-effort", Arc::new(no_effort_driver));
        let stub_cfg = resolve_spawn_config_in(
            &registry,
            &SpawnResolutionInput::builder()
                .task_driver("stub-no-effort")
                .effort_level(EffortLevel::Medium)
                .build(),
        )
        .unwrap();
        assert_eq!(stub_cfg.effort_value, None);
        assert_eq!(stub_cfg.effort_source, EffortResolutionSource::NoEffortKnob);
        assert_eq!(stub_cfg.persisted_effort_value(), None);
    }
}

#[cfg(test)]
mod work_type_tests;

#[cfg(test)]
mod native_owner_tests;

#[cfg(test)]
mod investigation_routing_tests;

#[cfg(test)]
mod codex_reasoning_effort_tests;
