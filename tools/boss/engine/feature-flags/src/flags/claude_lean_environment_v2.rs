use crate::{ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec};
use crate::{GuardrailSample, QualificationSource};

/// Key of the Claude-only lean-environment restart: launch Claude workers without
/// personal skills/slash commands, inherited MCP servers, unused built-in tools,
/// or the user-level `CLAUDE.md`. No lane; it may overlap any other experiment.
pub const CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT: &str = "claude_lean_environment_v2";

/// Splits [`CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT`] between half of families and all.
pub const CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG: &str = "claude_lean_environment_v2_ab_split";

pub const RANK: u32 = 360;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
    description: "Experiment `claude_lean_environment_v2` (token-consumption investigation R3 step 1; no lane). \
             Treated Claude workers of every kind launch with skills and slash commands disabled \
             (`--disable-slash-commands`), no inherited MCP servers (`--strict-mcp-config`), setting sources \
             restricted to `project,local` (excluding the user-level `CLAUDE.md` while keeping project rules and \
             `--settings` hooks), and unused built-in tools (`Artifact`, `Workflow`, `ScheduleWakeup`, \
             `SendFeedback`, `ReportFindings`) removed alongside `AskUserQuestion`. Control launches are unchanged. \
             Which PR families are treated is decided by `claude_lean_environment_v2_ab_split`, and every launch \
             records its family's arm in the execution's launch record so the arms can be compared in the Token \
             Usage window. Has no effect while `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: \
             set false and the next launch gets today's launch line; a worker already running keeps the one it \
             started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    370,
    FeatureFlagSpec {
        name: CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG,
        description: "Run `claude_lean_environment_v2` as an A/B experiment on half of PR families, chosen by a stable \
             hash of the PR family and the experiment key. A work item and all of its revisions, reviews and guides \
             share one arm. On: half of families are treated and the rest are control. Off: every family is \
             treated. Has no effect while `claude_lean_environment_v2` is off. DEFAULT ON, so switching \
             `claude_lean_environment_v2` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 50;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment Claude workers launch without skills, inherited MCP servers, user-level settings or unused tools; control workers launch with the usual environment.",
    key: CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
    lane: None,
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::QualifyingRuns),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude"]),
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::experiments::RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
    use crate::tests::store;
    use crate::*;

    #[test]
    fn the_store_lists_claude_lean_environment_as_off_then_split() {
        let (_tmp, store) = store();
        let listing = || {
            store
                .list_experiments()
                .into_iter()
                .find(|listing| listing.spec.key == CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
                .expect("claude_lean_environment is registered")
        };
        assert_eq!(listing().state, ExperimentListState::Off);
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        assert_eq!(listing().state, ExperimentListState::Split);
    }

    #[test]
    fn claude_lean_environment_is_a_laneless_split() {
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
            .expect("claude_lean_environment is registered");
        assert_eq!(spec.lane, None);
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG);
    }

    #[test]
    fn claude_lean_environment_runs_alongside_other_experiments() {
        let on = [
            TOKEN_EXPERIMENTS_FLAG,
            CI_FIX_STANDARD_TIER_V2_EXPERIMENT,
            CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
        ];
        let flag = |name: &str| on.contains(&name);
        for key in [CI_FIX_STANDARD_TIER_V2_EXPERIMENT, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT] {
            assert_eq!(
                experiment_state(&EXPERIMENT_REGISTRY, key, &flag),
                ExperimentState::All,
                "{key}"
            );
        }
        let resolved = resolve_arms(&EXPERIMENT_REGISTRY, &flag, &|_| 0);
        assert!(resolved.is_treated(CI_FIX_STANDARD_TIER_V2_EXPERIMENT));
        assert!(resolved.is_treated(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT));
        assert!(!resolved.is_treated(BATCHED_SEARCH_EXPERIMENT));
        assert!(!resolved.is_treated(WORKER_AUTOCOMPACT_EXPERIMENT));
        assert!(!resolved.is_treated(REVIEW_GUIDE_WHEN_READY_EXPERIMENT));
        assert!(!resolved.is_treated(POST_MERGE_REVIEW_SLIM_EXPERIMENT));
    }

    #[test]
    fn the_store_starts_splits_and_stops_claude_lean_environment_from_its_flags() {
        let (_tmp, store) = store();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        assert_eq!(
            store.experiment_state(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            ExperimentState::Split
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 10)
                .get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store
                .resolve_experiment_arms(|_| 90)
                .get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        store.set(CLAUDE_LEAN_ENVIRONMENT_AB_SPLIT_FLAG, false).unwrap();
        assert_eq!(
            store.experiment_state(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            ExperimentState::All
        );
        assert!(
            store
                .resolve_experiment_arms(|_| 90)
                .is_treated(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT)
        );

        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert!(store.resolve_experiment_arms(|_| 10).is_empty());
        store.set(TOKEN_EXPERIMENTS_FLAG, true).unwrap();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, false).unwrap();
        assert!(store.resolve_experiment_arms(|_| 10).is_empty());
    }

    #[test]
    fn the_store_stops_a_recorded_experiment_that_has_been_turned_off() {
        let (_tmp, store) = store();
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        let mut recorded = store.resolve_experiment_arms(|_| 90);
        assert_eq!(
            recorded.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Control)
        );

        // Still running: the record is untouched, whichever arm the family drew.
        let mut still_running = recorded.clone();
        store.stop_experiments_not_running(&mut still_running);
        assert_eq!(still_running, recorded);

        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, false).unwrap();
        store.stop_experiments_not_running(&mut recorded);
        assert_eq!(
            recorded.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
            Some(ExperimentArm::Stopped)
        );
    }

    #[test]
    fn lean_environment_restart_uses_a_fresh_claude_only_key() {
        let (_tmp, store) = store();
        let old = RETIRED_CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT;
        assert_eq!(experiment_applicable_drivers(old), ApplicableDrivers::Only(&["claude"]));
        let retired = retired_experiment(old).unwrap();
        assert_eq!(retired.outcome, RetiredExperimentOutcome::Restarted);
        assert_eq!(store.experiment_state(old), ExperimentState::Off);
        assert_ne!(old, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT);
        store.set(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, true).unwrap();
        for driver in ["codex", "grok", "agy", "agy-3p"] {
            let arms = store.resolve_experiment_arms_for_driver(driver, |_| panic!("inapplicable driver drew an arm"));
            assert_eq!(
                arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
                Some(ExperimentArm::NotApplicable)
            );
            assert_eq!(arms.get(old), None);
        }
        for (bucket, expected) in [(0, ExperimentArm::Treatment), (99, ExperimentArm::Control)] {
            let arms = store.resolve_experiment_arms_for_driver("claude", |_| bucket);
            assert_eq!(arms.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT), Some(expected));
            assert_eq!(arms.get(old), None);
        }
        let mut retry: ExperimentArmSet = [(old, ExperimentArm::Treatment)].into_iter().collect();
        store.stop_experiments_not_running(&mut retry);
        assert_eq!(retry.get(old), Some(ExperimentArm::Stopped));
        assert_eq!(retry.get(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT), None);
    }
}
