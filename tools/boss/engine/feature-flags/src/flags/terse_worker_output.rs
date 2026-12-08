use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec,
};
use crate::{GuardrailSample, QualificationSource};

/// Key of the first terse worker output experiment, which put the directive
/// in the worker prompt body. Retired in favour of
/// [`TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT`]: a placement change is a new
/// key, so runs under the two placements never mix in one report. It holds no
/// lane and has no flags; its recorded arms still read through
/// `boss cost experiment terse_worker_output`.
pub const TERSE_WORKER_OUTPUT_EXPERIMENT: &str = "terse_worker_output";

/// Key of the terse worker output experiment, version two: tell Standard
/// workers not to narrate between tool calls while preserving deliverables and
/// required structured outputs, delivered through each driver's
/// developer/system instruction channel (prompt top only for a driver with no
/// such channel). Shares the `worker_prompt` lane with `blocking_waits`
/// (registered after it).
pub const TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT: &str = "terse_worker_output_instructions";

/// Splits [`TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT`] between half of
/// families and all.
pub const TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG: &str = "terse_worker_output_instructions_ab_split";

pub const RANK: u32 = 300;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
    description: "Experiment `terse_worker_output_instructions` (lane `worker_prompt`, held while \
             `blocking_waits` is splitting); version two of `terse_worker_output`, which put the same directive in the prompt \
             body. Treated Standard workers are told not to narrate, announce next steps, or recap between tool \
             calls while preserving PR titles/bodies, commit messages, requested documents, required structured \
             markers, and answers to questions or probes. The directive is delivered through the driver's own \
             developer/system instruction channel (Claude `--append-system-prompt`, Codex `developer_instructions`, \
             Grok `--rules`), appended to any instructions the driver already carries and kept out of the prompt \
             body; a driver with no such channel (Agy) keeps it at the top of the prompt. Which PR families are \
             treated is decided by `terse_worker_output_instructions_ab_split`, and every launch records its \
             family's arm in the execution's launch record so the arms can be compared in `boss cost experiment`, \
             separately from runs under the retired prompt placement. Has no effect while `token_experiments` is \
             off, and is held back while an earlier-registered experiment in the `worker_prompt` lane \
             (`blocking_waits`) is splitting. DEFAULT OFF: ships inert. Kill switch: set false and the next launch gets \
             today's prompt and launch line; a worker already running keeps the ones it started with.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[(
    310,
    FeatureFlagSpec {
        name: TERSE_WORKER_OUTPUT_INSTRUCTIONS_AB_SPLIT_FLAG,
        description: "Run `terse_worker_output_instructions` as an A/B experiment on half of PR families, chosen by a \
             stable hash of the PR family and the experiment key. A work item and all of its revisions, reviews and \
             guides share one arm. On: half of families are treated and the rest are control. Off: every family is \
             treated. Has no effect while `terse_worker_output_instructions` is off. DEFAULT ON, so switching \
             `terse_worker_output_instructions` on starts the split; turn this off to treat every family.",
        category: EXPERIMENT_FLAG_CATEGORY,
        default_enabled: true,
        capability_id: None,
    },
)];

pub const EXPERIMENT_PRIORITY: u32 = 130;
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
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
