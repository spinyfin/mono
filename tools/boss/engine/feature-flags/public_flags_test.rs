use boss_feature_flags::{REGISTRY, flags::detect_pr_cold_fallback::SPEC};

#[test]
fn per_file_constants_are_available_to_downstream_crates() {
    assert_eq!(SPEC.name, "detect_pr_cold_fallback");
    assert!(REGISTRY.iter().any(|flag| flag.name == SPEC.name));
}
