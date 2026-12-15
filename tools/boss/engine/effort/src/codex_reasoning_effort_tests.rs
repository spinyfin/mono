//! Unit tests for the `codex_reasoning_effort` effort step-down.

use super::*;
use boss_protocol::{EffortLevel, ExecutionKind, ReasoningMode, TaskKind};

#[test]
fn codex_standard_coding_runs_step_down_one_notch_keeping_model_and_addendum() {
    let cases = [
        (
            EffortLevel::Max,
            "max",
            "xhigh",
            EffortResolutionSource::CodexReasoningEffort,
        ),
        (
            EffortLevel::Large,
            "xhigh",
            "high",
            EffortResolutionSource::CodexReasoningEffort,
        ),
        (
            EffortLevel::Medium,
            "high",
            "medium",
            EffortResolutionSource::CodexReasoningEffort,
        ),
        (
            EffortLevel::Small,
            "medium",
            "low",
            EffortResolutionSource::CodexReasoningEffort,
        ),
        (EffortLevel::Trivial, "low", "low", EffortResolutionSource::EffortLevel),
    ];

    for kind in [
        ExecutionKind::TaskImplementation,
        ExecutionKind::ChoreImplementation,
        ExecutionKind::RevisionImplementation,
        ExecutionKind::CiRemediation,
        ExecutionKind::ConflictResolution,
    ] {
        for (level, control_effort, treated_effort, expected_source) in cases {
            let control = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .task_driver("codex")
                    .execution_kind(&kind)
                    .kind(&TaskKind::Task)
                    .reasoning(ReasoningMode::Standard)
                    .effort_level(level)
                    .codex_reasoning_effort(false)
                    .build(),
            )
            .unwrap();
            let treated = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .task_driver("codex")
                    .execution_kind(&kind)
                    .kind(&TaskKind::Task)
                    .reasoning(ReasoningMode::Standard)
                    .effort_level(level)
                    .codex_reasoning_effort(true)
                    .build(),
            )
            .unwrap();

            assert_eq!(control.effort_value, Some(control_effort), "{kind:?} {level:?}");
            assert_eq!(control.effort_source, EffortResolutionSource::EffortLevel);
            assert_eq!(treated.effort_value, Some(treated_effort), "{kind:?} {level:?}");
            assert_eq!(treated.effort_source, expected_source, "{kind:?} {level:?}");
            assert_eq!(treated.persisted_effort_value(), Some(treated_effort));
            assert_eq!(treated.model, control.model, "model must not change");
            assert_eq!(treated.effort_level, control.effort_level, "row effort_level preserved");
            assert_eq!(
                treated.prompt_addendum, control.prompt_addendum,
                "prompt addendum must not change"
            );
        }
    }
}

#[test]
fn codex_reasoning_effort_never_treats_investigation_unset_or_non_codex_runs() {
    // Investigation reasoning is never treated.
    for reasoning in [Some(ReasoningMode::Investigation), None] {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&TaskKind::Task)
                .maybe_reasoning(reasoning)
                .effort_level(EffortLevel::Medium)
                .codex_reasoning_effort(true)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.effort_value, Some("high"), "reasoning={reasoning:?}");
        assert_eq!(cfg.effort_source, EffortResolutionSource::EffortLevel);
    }

    // Unset effort level stays DriverDefault (None).
    let unset = resolve_spawn_config(
        &SpawnResolutionInput::builder()
            .task_driver("codex")
            .execution_kind(&ExecutionKind::TaskImplementation)
            .kind(&TaskKind::Task)
            .reasoning(ReasoningMode::Standard)
            .codex_reasoning_effort(true)
            .build(),
    )
    .unwrap();
    assert_eq!(unset.effort_value, None);
    assert_eq!(unset.effort_source, EffortResolutionSource::DriverDefault);

    // Other drivers (including Bedrock which shares the Codex CLI harness) are never treated.
    for driver in ["claude", "grok", "agy", "bedrock"] {
        let control = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver(driver)
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&TaskKind::Task)
                .reasoning(ReasoningMode::Standard)
                .effort_level(EffortLevel::Medium)
                .codex_reasoning_effort(false)
                .build(),
        )
        .unwrap();
        let treated = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver(driver)
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&TaskKind::Task)
                .reasoning(ReasoningMode::Standard)
                .effort_level(EffortLevel::Medium)
                .codex_reasoning_effort(true)
                .build(),
        )
        .unwrap();
        assert_eq!(treated.effort_value, control.effort_value, "driver={driver}");
        assert_eq!(treated.effort_source, control.effort_source, "driver={driver}");
    }

    // Non-coding execution kinds (reviews, review guides, progression, triage, etc.) are never treated.
    for kind in [
        ExecutionKind::PrReview,
        ExecutionKind::PrReviewGuide,
        ExecutionKind::Progression,
        ExecutionKind::AutomationTriage,
        ExecutionKind::AnswerAgent,
        ExecutionKind::InvestigationImplementation,
        ExecutionKind::ProductDesign,
        ExecutionKind::ProjectDesign,
    ] {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("codex")
                .execution_kind(&kind)
                .kind(&TaskKind::Task)
                .reasoning(ReasoningMode::Standard)
                .effort_level(EffortLevel::Medium)
                .codex_reasoning_effort(true)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.effort_value, Some("high"), "kind={kind:?}");
        assert_eq!(cfg.effort_source, EffortResolutionSource::EffortLevel);
    }
}
