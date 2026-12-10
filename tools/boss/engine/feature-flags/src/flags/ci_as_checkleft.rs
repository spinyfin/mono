// Experiment `ci_as_checkleft`: remove the worker's pre-push `checkleft run`
// gate and rely on CI's checkleft step instead.

use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
    GuardrailSample, QualificationSource,
};

/// Experiment key and primary feature flag name.
pub const KEY: &str = "ci_as_checkleft";

/// Companion flag splitting [`KEY`] between half of families (default) and all.
pub const AB_SPLIT_FLAG: &str = "ci_as_checkleft_ab_split";

/// Debug-pane position after all legacy flags.
pub const RANK: u32 = 1000;

/// Lane priority in `ExperimentLane::WorkerPrompt`, after `blocking_waits`
/// (120), `terse_worker_output_instructions` (130), and
/// `ci_fix_detailed_brief` (150).
pub const EXPERIMENT_PRIORITY: u32 = 160;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KEY,
    description: "Experiment `ci_as_checkleft` (lane `worker_prompt`, held while `blocking_waits`, \
        `terse_worker_output_instructions`, or `ci_fix_detailed_brief` is splitting). In local \
        repositories with Buildkite CI and a root `CHECKS.yaml`/`CHECKS.toml`, treated Standard \
        workers skip the pre-push `checkleft run` gate (both cube's push gate and the PreToolUse \
        push hook, plus the pre-push checkleft rules/prompt instructions), push directly, wait on \
        CI in the same run (`gh pr checks <pr-number> --watch`), and treat CI checkleft failures \
        like local lint output until green. Local builds/tests and running individual checks while \
        fixing a lint failure remain allowed. Control keeps today's gate and prompt byte for byte. \
        Which families are treated is decided by `ci_as_checkleft_ab_split`, and every launch \
        records its family's arm in the execution's launch record. Has no effect while \
        `token_experiments` is off. DEFAULT OFF: ships inert. Kill switch: set false and the next \
        launch (including a retry) restores today's pre-push checkleft gate; a worker already \
        running keeps the environment and instructions it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    1001,
    FeatureFlagSpec {
        name: AB_SPLIT_FLAG,
        description: "Run `ci_as_checkleft` as an A/B experiment on half of PR families, chosen by \
            a stable hash of the PR family and the experiment key. A work item and all of its \
            revisions, reviews and guides share one arm. On: half of families are treated and the \
            rest are control. Off: every family is treated. Has no effect while `ci_as_checkleft` \
            is off. DEFAULT ON, so switching `ci_as_checkleft` on starts the split; turn this off \
            to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: KEY,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: Some(GuardrailSample::Families),
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::tests::store;
    use crate::*;

    #[test]
    fn ci_as_checkleft_ships_off_and_queues_behind_every_earlier_worker_prompt_experiment() {
        let key = crate::flags::ci_as_checkleft::KEY;
        let split_flag = crate::flags::ci_as_checkleft::AB_SPLIT_FLAG;
        let position = |k: &str| EXPERIMENT_REGISTRY.iter().position(|spec| spec.key == k).unwrap();
        for earlier in [
            BLOCKING_WAITS_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
        ] {
            assert!(
                position(earlier) < position(key),
                "{earlier} must precede {key} in worker_prompt lane"
            );
        }
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == key)
            .expect("ci_as_checkleft is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.requires.is_empty());
        assert!(spec.splits);
        assert_eq!(ab_split_flag_name(spec.key), split_flag);
        assert_eq!(spec.focus.applicable_drivers, ApplicableDrivers::All);
        assert_eq!(spec.focus.primary_stage, "filed_work");

        // Default off: nothing is assigned until the repo owner switches it on.
        let (_tmp, store) = store();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
        assert!(!store.resolve_experiment_arms(|_| 10).is_treated(key));

        // Alone in the lane it runs its split.
        store.set(key, true).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Split);

        // Every earlier worker-prompt experiment holds
        // the lane against it so they cannot run simultaneously.
        for holder in [
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            BLOCKING_WAITS_EXPERIMENT,
        ] {
            store.set(holder, true).unwrap();
            assert_eq!(store.experiment_state(key), ExperimentState::Held { holder });
            assert_eq!(store.resolve_experiment_arms(|_| 10).get(key), None);
        }
        for holder in [
            BLOCKING_WAITS_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
            CI_FIX_DETAILED_BRIEF_EXPERIMENT,
        ] {
            store.set(holder, false).unwrap();
        }

        // The split flag defaults on; turning it off treats every family.
        assert_eq!(
            store.resolve_experiment_arms(|_| 10).get(key),
            Some(ExperimentArm::Treatment)
        );
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(key),
            Some(ExperimentArm::Control)
        );
        store.set(split_flag, false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::All);
        assert_eq!(
            store.resolve_experiment_arms(|_| 90).get(key),
            Some(ExperimentArm::Treatment)
        );
        store.set(key, false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
    }
}
