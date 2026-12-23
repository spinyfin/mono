use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Key of the exploration-subagent experiment (token-consumption investigation
/// R7 step 3): define a cheap-model read-only exploration subagent in the
/// per-run `.claude/agents/` directory and tell treated Claude Standard
/// workers to route "where does X live" questions to it and re-read before
/// editing.
pub const EXPLORATION_SUBAGENT_EXPERIMENT: &str = "exploration_subagent";

/// Splits [`EXPLORATION_SUBAGENT_EXPERIMENT`] between half of families and all.
pub const EXPLORATION_SUBAGENT_AB_SPLIT_FLAG: &str = "exploration_subagent_ab_split";

pub const RANK: u32 = 610;
pub const EXPERIMENT_PRIORITY: u32 = 200;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: EXPLORATION_SUBAGENT_EXPERIMENT,
    description: "Experiment `exploration_subagent` (token-consumption investigation R7 step 3; lane \
                 `worker_prompt`). Treated Claude Standard workers receive a read-only Haiku subagent definition \
                 in `.claude/agents/` (`boss-explorer`) and a brief rule telling them to delegate \"where does X \
                 live\" lookup questions to it and always re-read exact lines before editing. Reviewers, other \
                 non-Standard worker kinds, non-Claude drivers, and remote workers are never treated. Control \
                 launches are unchanged and clean up any leftover agent file from reused workspaces. Which PR \
                 families are treated is decided by `exploration_subagent_ab_split`, and every launch records its \
                 family's arm in the execution's launch record. Has no effect while `token_experiments` is off, \
                 and is held back while an earlier-registered experiment in the `worker_prompt` lane is splitting. \
                 DEFAULT OFF: ships inert. Kill switch: set false and the next launch gets today's prompt and no \
                 subagent file; a worker already running keeps what it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    620,
    FeatureFlagSpec {
        name: EXPLORATION_SUBAGENT_AB_SPLIT_FLAG,
        description: "Run `exploration_subagent` as an A/B experiment on half of Claude-first PR families, chosen \
                 by a stable hash of the PR family and the experiment key. A work item and all of its revisions, \
                 reviews and guides share one arm. On: half of Claude-first families are treated and the rest are \
                 control. Off: every Claude-first family is treated. Has no effect while `exploration_subagent` \
                 is off. DEFAULT ON, so switching `exploration_subagent` on starts the split; turn this off to \
                 treat every applicable family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treated local Claude Standard workers delegate codebase-discovery lookups to a read-only Haiku subagent and re-read exact lines before editing; control workers keep the standard exploration workflow.",
    key: EXPLORATION_SUBAGENT_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn exploration_subagent_is_registered_in_worker_prompt_lane_and_ships_inert() {
        let spec = ExperimentKey::EXPLORATION_SUBAGENT.spec();
        assert_eq!(spec.key, EXPLORATION_SUBAGENT_EXPERIMENT);
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), EXPLORATION_SUBAGENT_AB_SPLIT_FLAG);
        assert_eq!(spec.focus.primary_stage, "filed_work");
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::Only(&["claude"]));
        assert_eq!(spec.focus.guardrail, Some(GuardrailSample::Families));

        let (_tmp, store) = store();
        assert_eq!(
            store.experiment_state(EXPLORATION_SUBAGENT_EXPERIMENT),
            ExperimentState::Off
        );
        assert!(store.resolve_experiment_arms_for_driver("claude", |_| 0).is_empty());

        store.set(EXPLORATION_SUBAGENT_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(EXPLORATION_SUBAGENT_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_driver("claude", |_| 10)
                .get(EXPLORATION_SUBAGENT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms_for_driver("claude", |_| 90)
                .get(EXPLORATION_SUBAGENT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );
        for driver in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
            assert_eq!(
                store
                    .resolve_experiment_arms_for_driver(driver, |_| panic!("inapplicable driver drew an arm"))
                    .get(EXPLORATION_SUBAGENT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable),
                "{driver}"
            );
        }

        // Earlier worker_prompt experiments hold the lane when splitting.
        for holder in [
            BLOCKING_WAITS_EXPERIMENT,
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
            crate::flags::ci_as_checkleft::KEY,
            CONTAINING_PROJECT_SLIM_EXPERIMENT,
        ] {
            store.set(holder, true).unwrap();
            assert_eq!(
                store.experiment_state(EXPLORATION_SUBAGENT_EXPERIMENT),
                ExperimentState::Held { holder }
            );
            assert_eq!(
                store
                    .resolve_experiment_arms_for_driver("claude", |_| 10)
                    .get(EXPLORATION_SUBAGENT_EXPERIMENT),
                None
            );
            store.set(holder, false).unwrap();
        }

        store.set(EXPLORATION_SUBAGENT_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(EXPLORATION_SUBAGENT_EXPERIMENT),
            ExperimentState::All
        );
        assert!(
            store
                .resolve_experiment_arms_for_driver("claude", |_| 90)
                .is_treated(EXPLORATION_SUBAGENT_EXPERIMENT)
        );

        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(EXPLORATION_SUBAGENT_EXPERIMENT),
            ExperimentState::Off
        );
    }
}
