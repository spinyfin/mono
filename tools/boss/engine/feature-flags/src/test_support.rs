//! Local flag and experiment registries for tests that exercise generic
//! store and handler behaviour without borrowing production registrations.

use super::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    Products, QualificationSource, Repos, RouteTrialSpec, TOKEN_EXPERIMENTS_FLAG, TrialCandidate, TrialEligibility,
    TrialGuardrails, TrialRootEligibility,
};

/// A standalone flag. `default_enabled` is the registry default the store
/// returns when the file has no override.
pub const fn flag(name: &'static str, default_enabled: bool) -> FeatureFlagSpec {
    FeatureFlagSpec {
        name,
        description: "test flag",
        category: "completion",
        default_enabled,
        capability_id: None,
    }
}

/// Master switch, default on, matching production.
pub const fn token_experiments() -> FeatureFlagSpec {
    FeatureFlagSpec {
        name: TOKEN_EXPERIMENTS_FLAG,
        description: "test master switch",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    }
}

/// Experiment switch flag, default off.
pub const fn experiment_switch(key: &'static str) -> FeatureFlagSpec {
    FeatureFlagSpec {
        name: key,
        description: "test experiment",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: false,
        capability_id: None,
    }
}

/// Split companion, default on. `name` is the full `<key>_ab_split` flag.
pub const fn experiment_split(name: &'static str) -> FeatureFlagSpec {
    FeatureFlagSpec {
        name,
        description: "test split",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    }
}

/// A splitting experiment. Callers override `lane`, `focus`, or `splits`
/// with a struct update when the behaviour under test needs a different shape.
pub const fn experiment(key: &'static str, lane: Option<ExperimentLane>) -> ExperimentSpec {
    ExperimentSpec {
        description: "Treatment differs from control in this test experiment.",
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

/// Master switch, experiment switch, and split companion for `key`.
pub fn splitting_experiment_flags(key: &'static str, split: &'static str) -> Vec<FeatureFlagSpec> {
    vec![token_experiments(), experiment_switch(key), experiment_split(split)]
}

/// A splitting route trial. Callers override fields with a struct update when
/// the behaviour under test needs a different candidate, share or eligibility.
pub const fn trial(key: &'static str) -> RouteTrialSpec {
    RouteTrialSpec {
        key,
        candidate: TrialCandidate::Driver("fixture_driver"),
        eligibility: TrialEligibility {
            classes: &["implementation"],
            roles: &[],
            root: TrialRootEligibility {
                effort_levels: &["trivial", "small", "medium"],
                reasoning: &["standard"],
                products: Products::All,
                repos: Repos::All,
            },
        },
        treatment_buckets: 10,
        guardrails: TrialGuardrails::DEFAULT,
    }
}
