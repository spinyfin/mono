/// Historical key of the adopted CI build workflow.
pub const CI_AS_BUILD_EXPERIMENT: &str = "ci_as_build";

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn ci_as_build_is_retired_as_adopted() {
        let retired = retired_experiment(CI_AS_BUILD_EXPERIMENT).expect("historical experiment");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted);
        assert_eq!(retired.on, "2026-12-09");
        assert!(experiment_spec(CI_AS_BUILD_EXPERIMENT).is_none());
        assert!(crate::REGISTRY.iter().all(|flag| !flag.name.starts_with("ci_as_build")));
        let arms = ExperimentArmSet::decode(r#"{"ci_as_build":"treatment"}"#).unwrap();
        assert!(arms.is_treated(CI_AS_BUILD_EXPERIMENT));
    }
}
