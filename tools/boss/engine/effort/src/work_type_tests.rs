use super::*;

#[test]
fn agy_generic_pool_automation_uses_helium_and_reverts_when_flag_off() {
    let input = SpawnResolutionInput::builder()
        .task_driver("agy")
        .execution_kind(&ExecutionKind::ChoreImplementation)
        .pool_model_override(PoolModelTier::Strong)
        .reasoning(ReasoningMode::Investigation)
        .effort_level(EffortLevel::Large)
        .build();
    let cfg = resolve_spawn_config(&input).unwrap();
    assert_eq!(cfg.model, "gemini-helium-xhigh");

    let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
    let legacy_cfg = resolve_spawn_config(&input).unwrap();
    assert_eq!(legacy_cfg.model, "gemini-4-hydrogen-xhigh");
}

#[test]
fn agy_execution_roles_override_inherited_reasoning_and_pool() {
    for (kind, expected_default, expected_legacy) in [
        (ExecutionKind::Progression, "gemini-helium", "gemini-4-hydrogen"),
        (ExecutionKind::AutomationTriage, "gemini-helium", "gemini-4-hydrogen"),
        (ExecutionKind::AnswerAgent, "gemini-helium", "gemini-4-hydrogen"),
        (ExecutionKind::ConflictResolution, "gemini-helium", "gemini-4-hydrogen"),
        (ExecutionKind::CiRemediation, "gemini-helium", "gemini-4-hydrogen"),
        (ExecutionKind::PrReview, "gemini-helium", "gemini-4-neon"),
        (ExecutionKind::PrReviewGuide, "gemini-helium", "gemini-4-neon"),
        (ExecutionKind::ProductDesign, "gemini-4-carbon", "gemini-4-carbon"),
        (ExecutionKind::ProjectDesign, "gemini-4-carbon", "gemini-4-carbon"),
        (
            ExecutionKind::InvestigationImplementation,
            "gemini-4-carbon",
            "gemini-4-carbon",
        ),
    ] {
        let input = SpawnResolutionInput::builder()
            .task_driver("agy")
            .execution_kind(&kind)
            .kind(&TaskKind::Design)
            .reasoning(ReasoningMode::Investigation)
            .pool_model_override(PoolModelTier::Strong)
            .effort_level(EffortLevel::Large)
            .build();
        let rung = if expected_default == "gemini-4-carbon" {
            "high"
        } else {
            "xhigh"
        };
        let cfg = resolve_spawn_config(&input).unwrap();
        assert_eq!(cfg.model, format!("{expected_default}-{rung}"), "{kind}");
        assert_eq!(cfg.effort_value, Some(rung));
        assert_eq!(cfg.model_source, ModelResolutionSource::ExecutionKind);

        let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
        let legacy_cfg = resolve_spawn_config(&input).unwrap();
        assert_eq!(legacy_cfg.model, format!("{expected_legacy}-{rung}"), "legacy {kind}");
        assert_eq!(legacy_cfg.effort_value, Some(rung));
        assert_eq!(legacy_cfg.model_source, ModelResolutionSource::ExecutionKind);
    }
}

#[test]
fn agy_revision_provenance_distinguishes_mechanical_and_review_work() {
    for (prefix, expected_default, expected_legacy) in [
        (
            boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
            "gemini-helium",
            "gemini-4-hydrogen",
        ),
        (
            boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
            "gemini-helium",
            "gemini-4-hydrogen",
        ),
        (
            boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
            "gemini-helium",
            "gemini-4-neon",
        ),
    ] {
        let origin = format!("{prefix}123");
        let input = SpawnResolutionInput::builder()
            .task_driver("agy")
            .execution_kind(&ExecutionKind::RevisionImplementation)
            .created_via(&origin)
            .kind(&TaskKind::Revision)
            .reasoning(ReasoningMode::Standard)
            .effort_level(EffortLevel::Medium)
            .build();
        let cfg = resolve_spawn_config(&input).unwrap();
        assert_eq!(cfg.model, format!("{expected_default}-high"));

        let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
        let legacy_cfg = resolve_spawn_config(&input).unwrap();
        assert_eq!(legacy_cfg.model, format!("{expected_legacy}-high"));
    }
}

#[test]
fn agy_design_and_investigation_rows_and_default() {
    for kind in [TaskKind::Design, TaskKind::Investigation] {
        let cfg = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .task_driver("agy")
                .execution_kind(&ExecutionKind::TaskImplementation)
                .kind(&kind)
                .reasoning(ReasoningMode::Standard)
                .effort_level(EffortLevel::Small)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.model, "gemini-4-carbon-medium");
    }
    for reasoning in [None, Some(ReasoningMode::Standard)] {
        let input = SpawnResolutionInput::builder()
            .task_driver("agy")
            .maybe_reasoning(reasoning)
            .build();
        let cfg = resolve_spawn_config(&input).unwrap();
        assert_eq!(cfg.model, "gemini-helium-medium");

        let _legacy = boss_engine_driver::test_support::agy_helium_default_override(false);
        let legacy_cfg = resolve_spawn_config(&input).unwrap();
        assert_eq!(legacy_cfg.model, "gemini-4-neon-medium");
    }
}

#[test]
fn work_type_input_does_not_change_other_driver_policies() {
    for driver in ["claude", "codex", "grok"] {
        for kind in [
            ExecutionKind::Progression,
            ExecutionKind::PrReview,
            ExecutionKind::CiRemediation,
            ExecutionKind::ProjectDesign,
        ] {
            for reasoning in [ReasoningMode::Standard, ReasoningMode::Investigation] {
                let input = SpawnResolutionInput::builder()
                    .task_driver(driver)
                    .reasoning(reasoning)
                    .effort_level(EffortLevel::Medium)
                    .build();
                let baseline = resolve_spawn_config(&input).map(|cfg| (cfg.model, cfg.effort_value, cfg.model_source));
                let with_kind = resolve_spawn_config(&SpawnResolutionInput {
                    execution_kind: Some(&kind),
                    ..input
                })
                .map(|cfg| (cfg.model, cfg.effort_value, cfg.model_source));
                assert_eq!(with_kind, baseline, "{driver} {kind}");
            }
        }
    }
}

#[test]
fn human_revision_with_investigation_reasoning_keeps_carbon() {
    let cfg = resolve_spawn_config(
        &SpawnResolutionInput::builder()
            .task_driver("agy")
            .execution_kind(&ExecutionKind::RevisionImplementation)
            .created_via("human")
            .kind(&TaskKind::Revision)
            .reasoning(ReasoningMode::Investigation)
            .effort_level(EffortLevel::Small)
            .build(),
    )
    .unwrap();
    assert_eq!(cfg.model, "gemini-4-carbon-medium");
}

#[test]
fn kiro_explicit_design_xhigh_refuses_ergo_but_keeps_claude_rung() {
    let registry =
        DriverRegistry::default().with_driver("kiro", std::sync::Arc::new(boss_engine_driver::KiroDriver::default()));
    for model in ["amazon-ergo", "claude-sonnet-5.5", "claude-opus-5.5"] {
        let input = SpawnResolutionInput::builder()
            .task_driver("kiro")
            .model_override(model)
            .kind(&TaskKind::Design)
            .design_reasoning_effort_xhigh(true)
            .build();
        let mapped = resolve_spawn_config_in(
            &registry,
            &SpawnResolutionInput {
                design_reasoning_effort_xhigh: false,
                effort_level: Some(EffortLevel::Large),
                ..input
            },
        )
        .unwrap();
        assert_eq!(mapped.effort_value, (model != "amazon-ergo").then_some("xhigh"));
        let result = resolve_spawn_config_in(&registry, &input);
        if model == "amazon-ergo" {
            assert!(matches!(
                result,
                Err(SpawnResolutionError::UnsupportedExplicitEffort { .. })
            ));
        } else {
            assert_eq!(result.unwrap().effort_value, Some("xhigh"));
        }
    }
}
