/// Historical key of the pre-merge always-on category bar. Adopted on
/// 2026-12-10 as the unconditional default. Retained for recorded experiment
/// readouts, never assigned to new launches.
pub const REVISION_GATE_BAR_EXPERIMENT: &str = "revision_gate_bar";

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn revision_gate_bar_is_retired_as_adopted() {
        let retired = retired_experiment(REVISION_GATE_BAR_EXPERIMENT).expect("historical experiment");
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Adopted);
        assert_eq!(retired.on, "2026-12-10");
        assert!(experiment_spec(REVISION_GATE_BAR_EXPERIMENT).is_none());
        assert!(
            crate::REGISTRY
                .iter()
                .all(|flag| !flag.name.starts_with("revision_gate_bar"))
        );
        let arms = ExperimentArmSet::decode(r#"{"revision_gate_bar":"treatment"}"#).unwrap();
        assert!(arms.is_treated(REVISION_GATE_BAR_EXPERIMENT));
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, REVISION_GATE_BAR_EXPERIMENT, &|_| true),
            ExperimentState::Off
        );
        let resolved = resolve_arms(&EXPERIMENT_REGISTRY, &|_| true, &|_| 0);
        assert!(!resolved.is_treated(REVISION_GATE_BAR_EXPERIMENT));
        assert_eq!(resolved.get(REVISION_GATE_BAR_EXPERIMENT), None);
    }
}
