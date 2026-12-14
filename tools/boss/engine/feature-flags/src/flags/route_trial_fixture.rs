// Collection fixture for route-trial declarations. Compiled into tests only;
// production builds declare no trial.

#[cfg(test)]
use crate::{
    EXPERIMENT_FLAG_CATEGORY, FeatureFlagSpec, Products, Repos, RouteTrialSpec, TrialCandidate, TrialEligibility,
    TrialGuardrails, TrialRootEligibility,
};

#[cfg(test)]
pub const RANK: u32 = 2000;

#[cfg(test)]
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "route_trial_fixture",
    description: "Collection fixture for route-trial declarations. Ships inert and names no live candidate; \
         enabling it has no routing effect. DEFAULT OFF.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
pub const TRIAL_PRIORITY: u32 = 1000;

#[cfg(test)]
pub const TRIAL: RouteTrialSpec = RouteTrialSpec {
    key: "route_trial_fixture",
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
    // Changing this share is a new key; see the crate README.
    treatment_buckets: 10,
    guardrails: TrialGuardrails::DEFAULT,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EXPERIMENT_REGISTRY, ExperimentLane, ExperimentState, REGISTRY, RETIRED_EXPERIMENTS, ROUTE_TRIAL_REGISTRY,
        assign_trial_arm, route_trial_spec, trial_state,
    };

    #[test]
    fn the_fixture_trial_is_collected_in_the_routing_lane() {
        let spec = route_trial_spec("route_trial_fixture").expect("collectors must emit GENERATED_TRIALS");
        assert_eq!(spec, TRIAL);
        assert_eq!(spec.key, "route_trial_fixture");
        assert_eq!(spec.treatment_buckets, 10);
        assert_eq!(spec.candidate, TrialCandidate::Driver("fixture_driver"));
        assert_eq!(spec.eligibility.classes, &["implementation"]);
        assert_eq!(spec.guardrails, TrialGuardrails::DEFAULT);
        assert_eq!(ExperimentLane::Routing.as_str(), "routing");
        assert!(
            ROUTE_TRIAL_REGISTRY.iter().any(|trial| trial.key == spec.key),
            "the fixture must appear in ROUTE_TRIAL_REGISTRY"
        );
        let flag = REGISTRY
            .iter()
            .find(|flag| flag.name == spec.key)
            .expect("the fixture flag must be collected with the trial");
        assert!(!flag.default_enabled);
        assert_eq!(flag.category, EXPERIMENT_FLAG_CATEGORY);
        assert!(
            EXPERIMENT_REGISTRY.iter().all(|experiment| experiment.key != spec.key),
            "a trial is not an experiment"
        );
        assert!(
            RETIRED_EXPERIMENTS.iter().all(|retired| retired.key != spec.key),
            "a trial key must not collide with a retired experiment"
        );
        assert_eq!(
            trial_state(&ROUTE_TRIAL_REGISTRY, spec.key, &|_| false),
            ExperimentState::Off
        );
        assert_eq!(
            trial_state(&ROUTE_TRIAL_REGISTRY, spec.key, &|name| name == spec.key),
            ExperimentState::Split
        );
        assert_eq!(
            assign_trial_arm(ExperimentState::Split, 9, spec.treatment_buckets),
            Some(crate::ExperimentArm::Treatment)
        );
        assert_eq!(
            assign_trial_arm(ExperimentState::Split, 10, spec.treatment_buckets),
            Some(crate::ExperimentArm::Control)
        );
    }
}
