use crate::QualificationSource;
use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};

/// Key of the blocking-waits experiment: a treated Claude Standard worker
/// starts a command expected to outlast the foreground limit in the background,
/// declares the wait and ends its turn; a treated Codex worker gets a longer
/// background-terminal timeout and a matching poll yield.
pub const BLOCKING_WAITS_EXPERIMENT: &str = "blocking_waits";

/// Splits [`BLOCKING_WAITS_EXPERIMENT`] between half of families and all.
pub const BLOCKING_WAITS_AB_SPLIT_FLAG: &str = "blocking_waits_ab_split";

pub const RANK: u32 = 510;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BLOCKING_WAITS_EXPERIMENT,
    description: "Experiment `blocking_waits` (token-consumption investigation R4 steps 1 and 3; lane \
             `worker_prompt`). Treated Claude Standard workers are told that a command expected to outlast the \
             ten-minute foreground limit is started in the background, declared with a wait declaration, and the \
             turn ended, so the session is resumed when the command exits instead of polling it. Treated Codex \
             Standard workers launch with a 15-minute background-terminal timeout and their rules ask for a \
             matching poll yield. Shorter commands stay in the foreground. Which PR families are treated is \
             decided by `blocking_waits_ab_split`, and every launch records its family's arm in the execution's \
             launch record. Has no effect while `token_experiments` is off, and is held back while another \
             experiment in the `worker_prompt` lane (for example `ci_fix_detailed_brief`) is splitting. DEFAULT OFF: ships \
             inert. Kill switch: set false and the next launch gets today's brief, rules and launch line; a worker \
             already running keeps the ones it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    520,
    FeatureFlagSpec {
        name: BLOCKING_WAITS_AB_SPLIT_FLAG,
        description: "Run `blocking_waits` as an A/B experiment on half of PR families, chosen by a stable hash of \
                 the PR family and the experiment key. A work item and all of its revisions, reviews and guides share \
                 one arm. On: half of families are treated and the rest are control. Off: every family is treated. Has \
                 no effect while `blocking_waits` is off. DEFAULT ON, so switching `blocking_waits` on starts the \
                 split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 120;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment workers background long commands and end the turn until they finish (Codex gets a 15-minute terminal timeout); control workers poll in the foreground as before.",
    key: BLOCKING_WAITS_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["claude", "codex"]),
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn blocking_waits_is_a_prompt_lane_split() {
        let spec = EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == BLOCKING_WAITS_EXPERIMENT)
            .expect("blocking_waits is registered");
        assert_eq!(spec.lane, Some(ExperimentLane::WorkerPrompt));
        assert!(spec.splits);
        assert!(spec.requires.is_empty());
        assert_eq!(ab_split_flag_name(spec.key), BLOCKING_WAITS_AB_SPLIT_FLAG);
        assert_eq!(spec.focus.primary_stage, "filed_work");
    }

    #[test]
    fn blocking_waits_is_not_held_by_retired_batched_search() {
        let on = [
            TOKEN_EXPERIMENTS_FLAG,
            BATCHED_SEARCH_EXPERIMENT,
            BLOCKING_WAITS_EXPERIMENT,
        ];
        let flag = |name: &str| on.contains(&name);
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, BLOCKING_WAITS_EXPERIMENT, &flag),
            ExperimentState::All
        );
        let split = [TOKEN_EXPERIMENTS_FLAG, BLOCKING_WAITS_EXPERIMENT];
        let flag = |name: &str| split.contains(&name) || name == BLOCKING_WAITS_AB_SPLIT_FLAG;
        assert_eq!(
            experiment_state(&EXPERIMENT_REGISTRY, BLOCKING_WAITS_EXPERIMENT, &flag),
            ExperimentState::Split
        );
    }
}
