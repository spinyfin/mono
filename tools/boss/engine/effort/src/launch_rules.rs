//! Shared launch rules used by both live worker spawn resolution and the
//! pure routing policy so the two paths cannot drift apart.

use boss_protocol::{
    DRIVER_SLUG_CODEX, EffortLevel, ExecutionKind, ReasoningMode, ReviewBatchMemberRole, ReviewModelTier, TaskKind,
};

use crate::{EffortResolutionSource, SpawnConfig, SpawnResolutionInput, sol};

/// Returns `true` when an execution matches the `codex_reasoning_effort`
/// run predicate (standard-reasoning coding work, never `investigation` and
/// never design/investigation document kinds, reviewers, triage, answer
/// agents, progression, or review guides).
pub fn is_codex_standard_reasoning_work(
    execution_kind: Option<&ExecutionKind>,
    kind: Option<&TaskKind>,
    reasoning: Option<ReasoningMode>,
) -> bool {
    reasoning == Some(ReasoningMode::Standard)
        && !matches!(
            kind,
            Some(TaskKind::Design | TaskKind::DesignPostmortem | TaskKind::Investigation)
        )
        && matches!(
            execution_kind,
            Some(
                ExecutionKind::TaskImplementation
                    | ExecutionKind::ChoreImplementation
                    | ExecutionKind::RevisionImplementation
                    | ExecutionKind::CiRemediation
                    | ExecutionKind::ConflictResolution
            )
        )
}

/// Step a Codex `model_reasoning_effort` value down by one notch, floored at
/// `"low"`. Returns `None` for any unrecognised value so callers never invent
/// an effort level.
pub const fn lower_codex_reasoning_effort(effort: &str) -> Option<&'static str> {
    match effort.as_bytes() {
        b"ultra" => Some("max"),
        b"max" => Some("xhigh"),
        b"xhigh" => Some("high"),
        b"high" => Some("medium"),
        b"medium" => Some("low"),
        b"low" => Some("low"),
        _ => None,
    }
}

/// Per-experiment launch-application reasons reported by spawn resolution.
/// `None` means the experiment changed the resolved model or effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpawnExperimentEvidence {
    pub investigation_routing_reason: Option<&'static str>,
    pub codex_reasoning_effort_reason: Option<&'static str>,
}

impl Default for SpawnExperimentEvidence {
    fn default() -> Self {
        Self {
            investigation_routing_reason: Some("not_evaluated"),
            codex_reasoning_effort_reason: Some("not_evaluated"),
        }
    }
}

/// Apply the `codex_reasoning_effort` step-down to a resolved driver effort
/// value without touching model selection or prompt addenda.
pub(crate) fn apply_codex_reasoning_effort(
    driver: &str,
    input: &SpawnResolutionInput<'_>,
    explicit_xhigh: bool,
    raw_effort_value: Option<&'static str>,
    raw_effort_source: EffortResolutionSource,
) -> (Option<&'static str>, EffortResolutionSource, Option<&'static str>) {
    if !input.codex_reasoning_effort {
        return (raw_effort_value, raw_effort_source, Some("not_treated"));
    }
    if driver != DRIVER_SLUG_CODEX {
        return (raw_effort_value, raw_effort_source, Some("driver"));
    }
    if input.reasoning != Some(ReasoningMode::Standard) {
        return (raw_effort_value, raw_effort_source, Some("not_standard_reasoning"));
    }
    if input.pool_model_override.is_some()
        || explicit_xhigh
        || !is_codex_standard_reasoning_work(input.execution_kind, input.kind, input.reasoning)
    {
        return (raw_effort_value, raw_effort_source, Some("worker_kind"));
    }
    let Some(current) = raw_effort_value else {
        return (raw_effort_value, raw_effort_source, Some("effort_unset"));
    };
    match lower_codex_reasoning_effort(current) {
        Some(lowered) if lowered != current => (Some(lowered), EffortResolutionSource::CodexReasoningEffort, None),
        Some(_) => (raw_effort_value, raw_effort_source, Some("effort_at_low_floor")),
        None => (raw_effort_value, raw_effort_source, Some("effort_unchanged")),
    }
}

/// Returns `true` when an execution matches the CI-fix standard-reasoning
/// experiment predicate (engine-minted CI-fix revision running with
/// [`ReasoningMode::Standard`]).
pub fn is_ci_fix_standard_reasoning(
    execution_kind: Option<&ExecutionKind>,
    created_via: Option<&str>,
    reasoning: Option<ReasoningMode>,
) -> bool {
    matches!(execution_kind, Some(ExecutionKind::RevisionImplementation))
        && created_via.is_some_and(|cv| cv.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX))
        && reasoning == Some(ReasoningMode::Standard)
}

/// Lower an effort level by one rung, floored at [`EffortLevel::Small`].
/// A row already at `Small` or `Trivial` is left unchanged.
pub const fn lower_effort_floored_at_small(level: EffortLevel) -> EffortLevel {
    match level {
        EffortLevel::Max => EffortLevel::Large,
        EffortLevel::Large => EffortLevel::Medium,
        EffortLevel::Medium => EffortLevel::Small,
        EffortLevel::Small => EffortLevel::Small,
        EffortLevel::Trivial => EffortLevel::Trivial,
    }
}

/// Review execution roles whose default tier, fixed effort, and effort-source
/// provenance are shared between live spawn resolution and the router.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSpawnRole {
    Member,
    Solo,
    Supervisor,
    PostMerge,
    Guide,
}

impl From<ReviewBatchMemberRole> for ReviewSpawnRole {
    fn from(role: ReviewBatchMemberRole) -> Self {
        match role {
            ReviewBatchMemberRole::PostMergeReviewer => Self::PostMerge,
            ReviewBatchMemberRole::Supervisor => Self::Supervisor,
            ReviewBatchMemberRole::AgyReviewer
            | ReviewBatchMemberRole::ClaudeReviewer
            | ReviewBatchMemberRole::CodexReviewer
            | ReviewBatchMemberRole::GrokReviewer => Self::Member,
        }
    }
}

/// Canonical model tier / fixed model, fixed effort, and effort provenance for
/// a [`ReviewSpawnRole`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewRoleDefaults {
    pub model_tier: Option<ReviewModelTier>,
    pub fixed_model: Option<&'static str>,
    pub fixed_effort: Option<EffortLevel>,
    pub effort_source: EffortResolutionSource,
}

impl ReviewRoleDefaults {
    /// Overwrites [`SpawnConfig::effort_source`] with this role's provenance
    /// unless the resolved driver/model has no effort knob.
    pub fn apply_effort_source(self, config: &mut SpawnConfig) {
        if config.effort_source != EffortResolutionSource::NoEffortKnob {
            config.effort_source = self.effort_source;
        }
    }
}

/// Single source of truth for review-role defaults across execution-runner and
/// the router.
pub const fn review_role_defaults(role: ReviewSpawnRole) -> ReviewRoleDefaults {
    match role {
        ReviewSpawnRole::Member => ReviewRoleDefaults {
            model_tier: None,
            fixed_model: None,
            fixed_effort: None,
            effort_source: EffortResolutionSource::ReviewProfile,
        },
        ReviewSpawnRole::Solo => ReviewRoleDefaults {
            model_tier: Some(ReviewModelTier::Fast),
            fixed_model: None,
            fixed_effort: Some(EffortLevel::Medium),
            effort_source: EffortResolutionSource::ReviewProfile,
        },
        ReviewSpawnRole::Supervisor => ReviewRoleDefaults {
            model_tier: Some(ReviewModelTier::Balanced),
            fixed_model: None,
            fixed_effort: None,
            effort_source: EffortResolutionSource::ReviewSupervisorProfile,
        },
        ReviewSpawnRole::PostMerge => ReviewRoleDefaults {
            model_tier: Some(ReviewModelTier::Strong),
            fixed_model: None,
            fixed_effort: Some(EffortLevel::Medium),
            effort_source: EffortResolutionSource::PostMergeReviewProfile,
        },
        ReviewSpawnRole::Guide => ReviewRoleDefaults {
            model_tier: None,
            fixed_model: Some(sol::ASTRA_MODEL),
            fixed_effort: Some(EffortLevel::Small),
            effort_source: EffortResolutionSource::ReviewGuideProfile,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_fix_predicate_requires_revision_prefix_and_standard_reasoning() {
        assert!(is_ci_fix_standard_reasoning(
            Some(&ExecutionKind::RevisionImplementation),
            Some("ci-fix:buildkite"),
            Some(ReasoningMode::Standard),
        ));
        assert!(!is_ci_fix_standard_reasoning(
            Some(&ExecutionKind::TaskImplementation),
            Some("ci-fix:buildkite"),
            Some(ReasoningMode::Standard),
        ));
        assert!(!is_ci_fix_standard_reasoning(
            Some(&ExecutionKind::RevisionImplementation),
            Some("pr_review:findings"),
            Some(ReasoningMode::Standard),
        ));
        assert!(!is_ci_fix_standard_reasoning(
            Some(&ExecutionKind::RevisionImplementation),
            Some("ci-fix:buildkite"),
            Some(ReasoningMode::Investigation),
        ));
        assert!(!is_ci_fix_standard_reasoning(
            None,
            Some("ci-fix:buildkite"),
            Some(ReasoningMode::Standard),
        ));
    }

    #[test]
    fn lower_effort_steps_down_and_floors_at_small() {
        assert_eq!(lower_effort_floored_at_small(EffortLevel::Max), EffortLevel::Large);
        assert_eq!(lower_effort_floored_at_small(EffortLevel::Large), EffortLevel::Medium);
        assert_eq!(lower_effort_floored_at_small(EffortLevel::Medium), EffortLevel::Small);
        assert_eq!(lower_effort_floored_at_small(EffortLevel::Small), EffortLevel::Small);
        assert_eq!(
            lower_effort_floored_at_small(EffortLevel::Trivial),
            EffortLevel::Trivial
        );
    }

    #[test]
    fn apply_effort_source_preserves_no_effort_knob() {
        let defaults = review_role_defaults(ReviewSpawnRole::PostMerge);
        let mut config = SpawnConfig::builder()
            .model("amazon-ergo".to_owned())
            .model_source(crate::ModelResolutionSource::TaskOverride)
            .driver("kiro".to_owned())
            .driver_source(crate::DriverResolutionSource::TaskOverride)
            .effort_source(EffortResolutionSource::NoEffortKnob)
            .build();
        defaults.apply_effort_source(&mut config);
        assert_eq!(config.effort_source, EffortResolutionSource::NoEffortKnob);

        config.effort_source = EffortResolutionSource::EffortLevel;
        defaults.apply_effort_source(&mut config);
        assert_eq!(config.effort_source, EffortResolutionSource::PostMergeReviewProfile);
    }

    #[test]
    fn lower_codex_reasoning_effort_steps_down_each_rung_and_floors_at_low() {
        assert_eq!(lower_codex_reasoning_effort("ultra"), Some("max"));
        assert_eq!(lower_codex_reasoning_effort("max"), Some("xhigh"));
        assert_eq!(lower_codex_reasoning_effort("xhigh"), Some("high"));
        assert_eq!(lower_codex_reasoning_effort("high"), Some("medium"));
        assert_eq!(lower_codex_reasoning_effort("medium"), Some("low"));
        assert_eq!(lower_codex_reasoning_effort("low"), Some("low"));
        assert_eq!(lower_codex_reasoning_effort("unknown"), None);
    }

    #[test]
    fn codex_standard_reasoning_work_predicate_covers_coding_kinds_and_excludes_investigation() {
        for exec_kind in [
            ExecutionKind::TaskImplementation,
            ExecutionKind::ChoreImplementation,
            ExecutionKind::RevisionImplementation,
            ExecutionKind::CiRemediation,
            ExecutionKind::ConflictResolution,
        ] {
            for task_kind in [TaskKind::Task, TaskKind::Chore, TaskKind::Revision, TaskKind::Followup] {
                assert!(
                    is_codex_standard_reasoning_work(Some(&exec_kind), Some(&task_kind), Some(ReasoningMode::Standard)),
                    "{exec_kind:?}/{task_kind:?} standard must match"
                );
                assert!(
                    !is_codex_standard_reasoning_work(
                        Some(&exec_kind),
                        Some(&task_kind),
                        Some(ReasoningMode::Investigation)
                    ),
                    "{exec_kind:?}/{task_kind:?} investigation must not match"
                );
                assert!(
                    !is_codex_standard_reasoning_work(Some(&exec_kind), Some(&task_kind), None),
                    "{exec_kind:?}/{task_kind:?} unset reasoning must not match"
                );
            }
            for doc_kind in [TaskKind::Design, TaskKind::DesignPostmortem, TaskKind::Investigation] {
                assert!(
                    !is_codex_standard_reasoning_work(Some(&exec_kind), Some(&doc_kind), Some(ReasoningMode::Standard)),
                    "{doc_kind:?} must never match"
                );
            }
        }
        for non_coding in [
            ExecutionKind::PrReview,
            ExecutionKind::PrReviewGuide,
            ExecutionKind::AutomationTriage,
            ExecutionKind::AnswerAgent,
            ExecutionKind::Progression,
            ExecutionKind::ProductDesign,
            ExecutionKind::ProjectDesign,
            ExecutionKind::InvestigationImplementation,
        ] {
            assert!(
                !is_codex_standard_reasoning_work(
                    Some(&non_coding),
                    Some(&TaskKind::Task),
                    Some(ReasoningMode::Standard)
                ),
                "{non_coding:?} must not match"
            );
        }
    }

    #[test]
    fn codex_reasoning_effort_treatment_lowers_effort_one_notch_without_changing_model() {
        use crate::{DriverRegistry, resolve_spawn_config_in_with_experiment_evidence};
        let registry = DriverRegistry::default();

        // Every EffortLevel on Codex + Standard reasoning: model and addendum stay identical to control.
        let cases = [
            (EffortLevel::Max, "max", "xhigh", None),
            (EffortLevel::Large, "xhigh", "high", None),
            (EffortLevel::Medium, "high", "medium", None),
            (EffortLevel::Small, "medium", "low", None),
            (EffortLevel::Trivial, "low", "low", Some("effort_at_low_floor")),
        ];
        for (level, control_val, treated_val, expected_reason) in cases {
            let control_input = SpawnResolutionInput::builder()
                .task_driver("codex")
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&TaskKind::Task)
                .effort_level(level)
                .reasoning(ReasoningMode::Standard)
                .build();
            let mut treated_input = control_input.clone();
            treated_input.codex_reasoning_effort = true;

            let mut control_ev = SpawnExperimentEvidence::default();
            let control =
                resolve_spawn_config_in_with_experiment_evidence(&registry, &control_input, &mut control_ev).unwrap();
            let mut treated_ev = SpawnExperimentEvidence::default();
            let treated =
                resolve_spawn_config_in_with_experiment_evidence(&registry, &treated_input, &mut treated_ev).unwrap();

            assert_eq!(control.effort_value, Some(control_val), "{level:?}");
            assert_eq!(treated.effort_value, Some(treated_val), "{level:?}");
            assert_eq!(treated.model, control.model, "{level:?} must not change model");
            assert_eq!(treated.effort_level, control.effort_level, "{level:?}");
            assert_eq!(treated.prompt_addendum, control.prompt_addendum, "{level:?}");
            assert_eq!(treated_ev.codex_reasoning_effort_reason, expected_reason, "{level:?}");
            assert_eq!(
                treated.effort_source,
                if expected_reason.is_none() {
                    EffortResolutionSource::CodexReasoningEffort
                } else {
                    EffortResolutionSource::EffortLevel
                },
                "{level:?}"
            );
        }

        // Unset effort level stays driver default (`None`), never inventing a flag.
        let mut unset_ev = SpawnExperimentEvidence::default();
        let unset = resolve_spawn_config_in_with_experiment_evidence(
            &registry,
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&TaskKind::Task)
                .reasoning(ReasoningMode::Standard)
                .codex_reasoning_effort(true)
                .build(),
            &mut unset_ev,
        )
        .unwrap();
        assert_eq!(unset.effort_value, None);
        assert_eq!(unset.effort_source, EffortResolutionSource::DriverDefault);
        assert_eq!(unset_ev.codex_reasoning_effort_reason, Some("effort_unset"));

        // Investigation reasoning on Codex is never treated.
        let mut inv_ev = SpawnExperimentEvidence::default();
        let inv = resolve_spawn_config_in_with_experiment_evidence(
            &registry,
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&TaskKind::Task)
                .effort_level(EffortLevel::Large)
                .reasoning(ReasoningMode::Investigation)
                .codex_reasoning_effort(true)
                .build(),
            &mut inv_ev,
        )
        .unwrap();
        assert_eq!(inv.effort_value, Some("xhigh"));
        assert_eq!(inv.effort_source, EffortResolutionSource::EffortLevel);
        assert_eq!(inv_ev.codex_reasoning_effort_reason, Some("not_standard_reasoning"));

        // Non-Codex drivers (including Bedrock which shares the Codex CLI harness) are never treated.
        for driver in ["claude", "grok", "agy", "bedrock"] {
            let mut ev = SpawnExperimentEvidence::default();
            let control = resolve_spawn_config_in_with_experiment_evidence(
                &registry,
                &SpawnResolutionInput::builder()
                    .task_driver(driver)
                    .execution_kind(&ExecutionKind::TaskImplementation)
                    .kind(&TaskKind::Task)
                    .effort_level(EffortLevel::Medium)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
                &mut SpawnExperimentEvidence::default(),
            )
            .unwrap();
            let treated = resolve_spawn_config_in_with_experiment_evidence(
                &registry,
                &SpawnResolutionInput::builder()
                    .task_driver(driver)
                    .execution_kind(&ExecutionKind::TaskImplementation)
                    .kind(&TaskKind::Task)
                    .effort_level(EffortLevel::Medium)
                    .reasoning(ReasoningMode::Standard)
                    .codex_reasoning_effort(true)
                    .build(),
                &mut ev,
            )
            .unwrap();
            assert_eq!(treated.effort_value, control.effort_value, "{driver}");
            assert_eq!(treated.effort_source, control.effort_source, "{driver}");
            assert_eq!(ev.codex_reasoning_effort_reason, Some("driver"), "{driver}");
        }
    }
}
