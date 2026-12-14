//! Shared launch rules used by both live worker spawn resolution and the
//! pure routing policy so the two paths cannot drift apart.

use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, ReviewBatchMemberRole, ReviewModelTier};

use crate::{EffortResolutionSource, SpawnConfig, sol};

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
}
