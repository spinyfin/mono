use crate::{
    EXPERIMENT_FLAG_CATEGORY, FeatureFlagSpec, Products, Repos, RouteTrialSpec, TrialCandidate, TrialEligibility,
    TrialGuardrails, TrialRootEligibility,
};

pub const RANK: u32 = 2000;
pub const BEDROCK_OPENCODE_TRIAL_5PCT_FLAG: &str = "bedrock_opencode_trial_5pct";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_OPENCODE_TRIAL_5PCT_FLAG,
    description: "Route ~5% of eligible Standard-reasoning implementation and revision families to the Bedrock \
         driver while the 1-worker concurrency cap overflows extra treatment launches. Control uses the ordinary \
         traffic split (Bedrock 0% by default). DEFAULT OFF: ships inert until the repo owner enables it.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const TRIAL_PRIORITY: u32 = 10;
pub const TRIAL: RouteTrialSpec = RouteTrialSpec {
    key: BEDROCK_OPENCODE_TRIAL_5PCT_FLAG,
    candidate: TrialCandidate::Driver("bedrock"),
    eligibility: TrialEligibility {
        classes: &["implementation", "revision"],
        roles: &[],
        root: TrialRootEligibility {
            effort_levels: &[],
            reasoning: &["standard"],
            products: Products::All,
            repos: Repos::All,
        },
    },
    // Changing this share is a new key; see the crate README.
    treatment_buckets: 5,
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
    fn the_bedrock_opencode_trial_is_collected_in_the_routing_lane() {
        let spec = route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG).expect("collectors must emit GENERATED_TRIALS");
        assert_eq!(spec, TRIAL);
        assert_eq!(spec.key, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG);
        assert_eq!(spec.treatment_buckets, 5);
        assert_eq!(spec.candidate, TrialCandidate::Driver("bedrock"));
        assert_eq!(spec.eligibility.classes, &["implementation", "revision"]);
        assert_eq!(spec.eligibility.root.reasoning, &["standard"]);
        assert_eq!(spec.guardrails, TrialGuardrails::DEFAULT);
        assert_eq!(ExperimentLane::Routing.as_str(), "routing");
        assert!(
            ROUTE_TRIAL_REGISTRY.iter().any(|trial| trial.key == spec.key),
            "the production trial must appear in ROUTE_TRIAL_REGISTRY"
        );
        let flag = REGISTRY
            .iter()
            .find(|flag| flag.name == spec.key)
            .expect("the trial flag must be collected with the trial");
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
            assign_trial_arm(ExperimentState::Split, 4, spec.treatment_buckets),
            Some(crate::ExperimentArm::Treatment)
        );
        assert_eq!(
            assign_trial_arm(ExperimentState::Split, 5, spec.treatment_buckets),
            Some(crate::ExperimentArm::Control)
        );
    }
}
