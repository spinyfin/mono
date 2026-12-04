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
