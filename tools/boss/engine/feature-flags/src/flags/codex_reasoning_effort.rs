use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentRunPredicate, ExperimentSpec,
    FeatureFlagSpec, GuardrailSample, QualificationSource,
};

/// Key of the Codex-only reasoning-effort experiment: lowers Codex's
/// `model_reasoning_effort` by one notch (floored at `low`) for
/// `standard`-reasoning work items while keeping the model unchanged.
pub const CODEX_REASONING_EFFORT_EXPERIMENT: &str = "codex_reasoning_effort";

/// Splits [`CODEX_REASONING_EFFORT_EXPERIMENT`] between half of eligible
/// Codex families and all.
pub const CODEX_REASONING_EFFORT_AB_SPLIT_FLAG: &str = "codex_reasoning_effort_ab_split";

pub const RANK: u32 = 455;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_REASONING_EFFORT_EXPERIMENT,
    description: "Experiment `codex_reasoning_effort` (no lane; Codex-only, standard reasoning only). \
             For a treated Codex-first PR family whose root work item uses `standard` reasoning, every \
             Codex standard-reasoning coding execution in the family (filed work, review-finding revisions, \
             CI fixes, conflict resolutions) launches with `model_reasoning_effort` one notch lower than \
             control (`max`→`xhigh`, `xhigh`→`high`, `high`→`medium`, `medium`→`low`, `low` unchanged) \
             without changing the selected model. `investigation` rows, non-Codex drivers, reviewers, and \
             review guides are never treated. Which eligible families are treated is decided by \
             `codex_reasoning_effort_ab_split`, and every launch records its family's arm and resolved \
             `effort_value` so outcomes and per-stage costs can be compared in `boss cost experiment \
             codex_reasoning_effort` and `boss cost rows`. Guardrail: after 40 families per arm, stop if \
             first-CI pass or merge rate drops >10 pp below control or revisions/family exceed 1.5x control. \
             While it splits, `review_fix_severity_bar` is held. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false \
             and the next launch (including a retry) gets control effort; a worker already running keeps the \
             effort it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    465,
    FeatureFlagSpec {
        name: CODEX_REASONING_EFFORT_AB_SPLIT_FLAG,
        description: "Run `codex_reasoning_effort` as an A/B experiment on half of eligible Codex standard-reasoning \
             PR families, chosen by a stable hash of the PR family and the experiment key. A work item and all of its \
             revisions, reviews and guides share one arm. On: half of eligible families are treated and the rest are \
             control. Off: every eligible family is treated. Has no effect while `codex_reasoning_effort` is off. \
             DEFAULT ON, so switching `codex_reasoning_effort` on starts the split; turn this off to treat every \
             eligible family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 85;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment Codex coding runs on standard-reasoning work use one notch less reasoning effort; control runs keep the usual effort on the same model.",
    key: CODEX_REASONING_EFFORT_EXPERIMENT,
    lane: None,
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::ExperimentMatches,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["codex"]),
        run_predicate: Some(ExperimentRunPredicate::CodexStandardReasoning),
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn codex_reasoning_effort_ships_off_with_codex_standard_metadata() {
        let spec = ExperimentKey::CODEX_REASONING_EFFORT.spec();
        assert_eq!(spec.key, CODEX_REASONING_EFFORT_EXPERIMENT);
        assert_eq!(spec.lane, None);
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), CODEX_REASONING_EFFORT_AB_SPLIT_FLAG);
        assert_eq!(spec.focus.primary_stage, "filed_work");
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::Only(&["codex"]));
        assert_eq!(
            spec.focus.run_predicate,
            Some(ExperimentRunPredicate::CodexStandardReasoning)
        );
        assert_eq!(spec.focus.guardrail, Some(GuardrailSample::Families));
        assert_eq!(spec.focus.qualification_source, QualificationSource::ExperimentMatches);
        assert_eq!(
            ExperimentRunPredicate::CodexStandardReasoning.label(),
            "Codex standard-reasoning work item"
        );
        assert!(ExperimentRunPredicate::CodexStandardReasoning.enrolls_only_standard_reasoning());

        let (_tmp, store) = store();
        assert!(!store.is_enabled(CODEX_REASONING_EFFORT_EXPERIMENT));
        assert!(store.is_enabled(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG));
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::Off
        );
    }

    #[test]
    fn codex_reasoning_effort_enrols_only_codex_standard_families() {
        let (_tmp, store) = store();
        store.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::Split
        );

        // Non-codex drivers record not_applicable without drawing a bucket, even on standard reasoning.
        for driver in ["claude", "grok", "agy", "agy-3p", "bedrock", "kiro"] {
            let arms = store.resolve_experiment_arms_for_launch(driver, Some("standard"), |_| {
                panic!("inapplicable driver {driver} drew a bucket")
            });
            assert_eq!(
                arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable),
                "{driver}"
            );
            assert!(!arms.is_treated(CODEX_REASONING_EFFORT_EXPERIMENT));
        }

        // Codex with investigation or unset reasoning records not_applicable without drawing a bucket.
        for reasoning in [Some("investigation"), None] {
            let arms = store.resolve_experiment_arms_for_launch("codex", reasoning, |_| {
                panic!("inapplicable reasoning {reasoning:?} drew a bucket")
            });
            assert_eq!(
                arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable),
                "{reasoning:?}"
            );
            assert!(!arms.is_treated(CODEX_REASONING_EFFORT_EXPERIMENT));
        }

        // Codex with standard reasoning splits cleanly into treatment and control.
        let treated = store.resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 10);
        assert_eq!(
            treated.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        let control = store.resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 90);
        assert_eq!(
            control.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Split off treats all eligible Codex standard families, still excludes investigation and non-codex.
        store.set(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::All
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 90)
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("investigation"), |_| {
                    panic!("investigation drew a bucket with split off")
                })
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("claude", Some("standard"), |_| {
                    panic!("claude drew a bucket with split off")
                })
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );

        // Kill switch turns the experiment off and stops recorded arms on retry.
        let mut recorded = treated;
        store.set(CODEX_REASONING_EFFORT_EXPERIMENT, false).unwrap();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(
            recorded.get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Stopped)
        );
        assert!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 10)
                .is_empty()
        );
    }
}
