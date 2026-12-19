use boss_feature_flags::{
    REGISTRY, ROUTE_TRIAL_REGISTRY, TrialCandidate, flags::detect_pr_cold_fallback::SPEC, route_trial_spec,
};

#[test]
fn per_file_constants_are_available_to_downstream_crates() {
    assert_eq!(SPEC.name, "detect_pr_cold_fallback");
    assert!(REGISTRY.iter().any(|flag| flag.name == SPEC.name));
}

#[test]
fn production_declares_the_bedrock_opencode_route_trial() {
    let spec = route_trial_spec("bedrock_opencode_trial_5pct").expect("the 5% Bedrock trial must be collected");
    assert_eq!(spec.treatment_buckets, 5);
    assert_eq!(spec.candidate, TrialCandidate::Driver("bedrock"));
    assert_eq!(spec.eligibility.classes, &["implementation", "revision"]);
    assert_eq!(spec.eligibility.root.reasoning, &["standard"]);
    let flag = REGISTRY
        .iter()
        .find(|flag| flag.name == spec.key)
        .expect("the trial flag must ship with the trial");
    assert!(!flag.default_enabled, "the trial ships inert");
    assert!(
        REGISTRY.iter().all(|flag| flag.name != "route_trial_fixture"),
        "the collection fixture is compiled into unit tests only"
    );
    assert!(
        ROUTE_TRIAL_REGISTRY.iter().any(|trial| trial.key == spec.key),
        "ROUTE_TRIAL_REGISTRY must include the production trial"
    );
}
