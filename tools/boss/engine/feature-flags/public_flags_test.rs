use boss_feature_flags::{REGISTRY, ROUTE_TRIAL_REGISTRY, flags::detect_pr_cold_fallback::SPEC};

#[test]
fn per_file_constants_are_available_to_downstream_crates() {
    assert_eq!(SPEC.name, "detect_pr_cold_fallback");
    assert!(REGISTRY.iter().any(|flag| flag.name == SPEC.name));
}

#[test]
fn production_declares_no_route_trial() {
    assert!(
        ROUTE_TRIAL_REGISTRY.is_empty(),
        "trial declarations ship separately; this crate currently collects none"
    );
    assert!(
        REGISTRY.iter().all(|flag| flag.name != "route_trial_fixture"),
        "the collection fixture is compiled into unit tests only"
    );
}
