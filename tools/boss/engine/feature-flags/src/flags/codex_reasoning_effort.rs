use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentRunPredicate, ExperimentSpec,
    FeatureFlagSpec, GuardrailSample, QualificationSource,
};

/// Key of the Codex reasoning-effort step-down experiment: lowers Codex
/// `model_reasoning_effort` by one notch (floored at `low`) for every Standard-
/// reasoning Codex coding execution in a treated PR family while keeping the
/// model unchanged.
pub const CODEX_REASONING_EFFORT_EXPERIMENT: &str = "codex_reasoning_effort";

/// Splits [`CODEX_REASONING_EFFORT_EXPERIMENT`] between half of families and all.
pub const CODEX_REASONING_EFFORT_AB_SPLIT_FLAG: &str = "codex_reasoning_effort_ab_split";

pub const RANK: u32 = 570;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_REASONING_EFFORT_EXPERIMENT,
    description: "Experiment `codex_reasoning_effort` (no lane; Codex-only, `standard` reasoning only). \
         For a treated Codex PR family whose root work item uses `standard` reasoning, every Codex coding execution \
         (filed work, review-finding revisions, CI fixes, conflict resolutions) with `standard` reasoning launches \
         with `model_reasoning_effort` one rung lower than control (`max` -> `xhigh`, `xhigh` -> `high`, \
         `high` -> `medium`, `medium` -> `low`; `low` stays at `low`), keeping the model, effort level, and prompt \
         addendum unchanged. `investigation` rows, non-Codex drivers, reviewers, review guides, and progression runs \
         are untouched; non-Codex and non-`standard` families record `not_applicable`. Which families are treated is \
         decided by `codex_reasoning_effort_ab_split`, and every launch records its family's arm, actual effort value, \
         and predicate match so outcomes and per-stage costs can be compared with `boss cost experiment \
         codex_reasoning_effort`. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill \
         switch: set false and the next launch (including a retry) reverts to control reasoning effort; a worker \
         already running keeps the effort it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    580,
    FeatureFlagSpec {
        name: CODEX_REASONING_EFFORT_AB_SPLIT_FLAG,
        description: "Run `codex_reasoning_effort` as an A/B experiment on half of eligible Codex `standard`-reasoning \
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

pub const EXPERIMENT_PRIORITY: u32 = 200;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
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
    use super::*;
    use crate::{
        ExperimentArm, ExperimentKey, ExperimentState, FeatureFlagsStore, TOKEN_EXPERIMENTS_FLAG, ab_split_flag_name,
    };

    #[test]
    fn codex_reasoning_effort_ships_inert_and_scopes_to_codex_standard_families() {
        let spec = ExperimentKey::CODEX_REASONING_EFFORT.spec();
        assert_eq!(spec.lane, None);
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), CODEX_REASONING_EFFORT_AB_SPLIT_FLAG);
        assert_eq!(spec.focus.primary_stage, "filed_work");
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::Only(&["codex"]));
        assert_eq!(spec.focus.guardrail, Some(GuardrailSample::Families));
        assert_eq!(spec.focus.qualification_source, QualificationSource::ExperimentMatches);
        assert_eq!(
            spec.focus.run_predicate,
            Some(ExperimentRunPredicate::CodexStandardReasoning)
        );
        assert_eq!(
            ExperimentRunPredicate::CodexStandardReasoning.required_family_reasoning(),
            Some("standard")
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = FeatureFlagsStore::new(tmp.path().join("flags.toml"));
        store.load().unwrap();

        // Ships inert by default.
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::Off
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 0)
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            None
        );

        // Enabling starts a 50/50 split because _ab_split defaults on.
        store.set(CODEX_REASONING_EFFORT_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::Split
        );

        // Codex + standard draws treatment/control by bucket.
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 49)
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 50)
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Non-codex drivers record not_applicable without drawing a bucket.
        for driver in ["claude", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
            let arms = store.resolve_experiment_arms_for_launch(driver, Some("standard"), |_| {
                panic!("inapplicable driver {driver} must not draw a bucket")
            });
            assert_eq!(
                arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable),
                "driver={driver}"
            );
        }

        // Codex with non-standard reasoning (investigation or unset) records not_applicable without drawing.
        for reasoning in [Some("investigation"), None] {
            let arms = store.resolve_experiment_arms_for_launch("codex", reasoning, |_| {
                panic!("inapplicable reasoning {reasoning:?} must not draw a bucket")
            });
            assert_eq!(
                arms.get(CODEX_REASONING_EFFORT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable),
                "reasoning={reasoning:?}"
            );
        }

        // Turning off _ab_split treats every eligible Codex standard family.
        store.set(CODEX_REASONING_EFFORT_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::All
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("standard"), |_| 99)
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_launch("codex", Some("investigation"), |_| 0)
                .get(CODEX_REASONING_EFFORT_EXPERIMENT),
            Some(ExperimentArm::NotApplicable)
        );

        // Master switch stops immediately.
        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::Off
        );
        store.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        store.set(CODEX_REASONING_EFFORT_EXPERIMENT, false).unwrap();
        assert_eq!(
            store.experiment_state(CODEX_REASONING_EFFORT_EXPERIMENT),
            ExperimentState::Off
        );
    }
}
