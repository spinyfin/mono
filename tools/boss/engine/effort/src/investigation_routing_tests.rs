//! Investigation routing: how a Claude design or investigation run resolves at
//! each effort level, and the launches the routing leaves alone.

use super::*;

/// Both populations routing can reach: a design (tier by kind) and an
/// investigation (tier by reasoning).
fn tiered_runs() -> [(TaskKind, ReasoningMode); 2] {
    [
        (TaskKind::Design, ReasoningMode::Standard),
        (TaskKind::Chore, ReasoningMode::Investigation),
    ]
}

fn resolve(kind: &TaskKind, reasoning: ReasoningMode, effort: Option<EffortLevel>) -> SpawnConfig {
    resolve_spawn_config(
        &SpawnResolutionInput::builder()
            .kind(kind)
            .reasoning(reasoning)
            .maybe_effort_level(effort)
            .build(),
    )
    .unwrap()
}

fn menu_effort(level: EffortLevel) -> Option<&'static str> {
    boss_engine_driver::DriverRegistry::default()
        .get("claude")
        .and_then(|driver| (driver.descriptor().model_menu.effort_value_for_level)(level))
}

#[test]
fn large_launches_at_high_on_the_design_model() {
    for (kind, reasoning) in tiered_runs() {
        let config = resolve(&kind, reasoning, Some(EffortLevel::Large));
        assert_eq!(config.effort_value, Some("high"), "{kind:?}");
        assert_eq!(config.effort_source, EffortResolutionSource::InvestigationRouting);
        assert_eq!(config.model, "fable", "{kind:?}: only the effort moves");
        assert_eq!(config.model_source, ModelResolutionSource::DesignInvestigationTier);
        assert_eq!(
            config.effort_level,
            Some(EffortLevel::Large),
            "the row's level is unchanged"
        );
        assert_eq!(config.investigation_routing_qualifies, Some(true));
    }
}

#[test]
fn small_and_medium_launch_on_opus_at_the_levels_own_effort() {
    for (kind, reasoning) in tiered_runs() {
        // An investigation already takes Opus from the tier itself, so only a
        // design is moved by routing.
        let routed = reasoning == ReasoningMode::Standard;
        for (level, effort) in [(EffortLevel::Small, "medium"), (EffortLevel::Medium, "high")] {
            let config = resolve(&kind, reasoning, Some(level));
            assert_eq!(config.model, "opus", "{kind:?} {level:?}");
            assert_eq!(
                config.model_source,
                if routed {
                    ModelResolutionSource::InvestigationRouting
                } else {
                    ModelResolutionSource::DesignInvestigationTier
                }
            );
            assert_eq!(
                config.effort_value,
                Some(effort),
                "{kind:?} {level:?}: only the model moves"
            );
            assert_eq!(config.investigation_routing_qualifies, Some(routed));
        }
    }
}

#[test]
fn trivial_max_and_unlevelled_runs_keep_the_tier_model_and_level_effort() {
    for (kind, reasoning) in tiered_runs() {
        for (level, effort) in [
            (Some(EffortLevel::Trivial), Some("low")),
            (Some(EffortLevel::Max), Some("max")),
            (None, None),
        ] {
            let config = resolve(&kind, reasoning, level);
            assert_eq!(
                config.model,
                if reasoning == ReasoningMode::Investigation && level == Some(EffortLevel::Trivial) {
                    "opus"
                } else {
                    "fable"
                },
                "{kind:?} {level:?}"
            );
            assert_eq!(config.model_source, ModelResolutionSource::DesignInvestigationTier);
            assert_eq!(config.effort_value, effort, "{kind:?} {level:?}");
            assert_eq!(config.investigation_routing_qualifies, Some(false));
        }
    }
}

#[test]
fn the_explicit_design_xhigh_setting_outranks_the_effort_step() {
    for (level, model) in [
        (EffortLevel::Small, "opus"),
        (EffortLevel::Medium, "opus"),
        (EffortLevel::Large, "fable"),
    ] {
        let config = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .effort_level(level)
                .design_reasoning_effort_xhigh(true)
                .build(),
        )
        .unwrap();
        assert_eq!(config.effort_value, Some("xhigh"), "{level:?}");
        assert_eq!(config.effort_source, EffortResolutionSource::DesignXhighOverride);
        assert_eq!(config.model, model, "{level:?}: the model step still applies");
        assert_eq!(config.investigation_routing_qualifies, Some(model == "opus"));
    }
}

#[test]
fn a_model_pin_or_pool_tier_is_never_routed() {
    for level in [EffortLevel::Small, EffortLevel::Medium, EffortLevel::Large] {
        let pinned = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .effort_level(level)
                .model_override("sonnet")
                .build(),
        )
        .unwrap();
        assert_eq!(pinned.model, "sonnet", "{level:?}");
        assert_eq!(pinned.model_source, ModelResolutionSource::TaskOverride);
        assert_eq!(pinned.effort_value, menu_effort(level), "{level:?}");
        assert_eq!(pinned.investigation_routing_qualifies, Some(false));

        // A first-round Deep reviewer is a Strong-tier pool run.
        let pooled = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .kind(&TaskKind::Design)
                .reasoning(ReasoningMode::Investigation)
                .effort_level(level)
                .pool_model_override(PoolModelTier::Strong)
                .build(),
        )
        .unwrap();
        assert_eq!(pooled.model, "opus", "{level:?}");
        assert_eq!(pooled.model_source, ModelResolutionSource::PoolStrongTier);
        assert_eq!(
            pooled.effort_value,
            menu_effort(level),
            "{level:?}: a pool run keeps the level's own effort",
        );
        assert_eq!(pooled.investigation_routing_qualifies, Some(false));
    }
}

#[test]
fn ordinary_runs_are_never_routed() {
    for level in [EffortLevel::Small, EffortLevel::Medium, EffortLevel::Large] {
        let config = resolve(&TaskKind::Chore, ReasoningMode::Standard, Some(level));
        assert_eq!(config.model, "sonnet", "{level:?}");
        assert_eq!(config.effort_value, menu_effort(level), "{level:?}");
        assert_eq!(config.investigation_routing_qualifies, Some(false));
    }
    // The post-mortem is structurally excluded from the tier, so from routing.
    let postmortem = resolve(
        &TaskKind::DesignPostmortem,
        ReasoningMode::Investigation,
        Some(EffortLevel::Medium),
    );
    assert_ne!(postmortem.model_source, ModelResolutionSource::InvestigationRouting);
    assert_eq!(postmortem.investigation_routing_qualifies, Some(false));
}

#[test]
fn other_drivers_are_never_routed() {
    for driver in ["codex", "agy"] {
        for level in [EffortLevel::Small, EffortLevel::Medium, EffortLevel::Large] {
            let config = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .task_driver(driver)
                    .kind(&TaskKind::Design)
                    .effort_level(level)
                    .build(),
            )
            .unwrap();
            assert_ne!(
                config.model_source,
                ModelResolutionSource::InvestigationRouting,
                "{driver} {level:?}"
            );
            assert_ne!(
                config.effort_source,
                EffortResolutionSource::InvestigationRouting,
                "{driver} {level:?}"
            );
            assert_eq!(config.investigation_routing_qualifies, Some(false));
        }
    }
}

#[test]
fn ci_fix_revisions_are_excluded_from_investigation_routing() {
    let created_via = format!("{}attempt-1", boss_protocol::CREATED_VIA_CI_FIX_PREFIX);
    for level in [EffortLevel::Small, EffortLevel::Medium, EffortLevel::Large] {
        let config = resolve_spawn_config(
            &SpawnResolutionInput::builder()
                .execution_kind(&ExecutionKind::RevisionImplementation)
                .created_via(created_via.as_str())
                .kind(&TaskKind::Revision)
                .reasoning(ReasoningMode::Investigation)
                .effort_level(level)
                .build(),
        )
        .unwrap();
        assert_eq!(
            config.model,
            if level == EffortLevel::Large { "fable" } else { "opus" },
            "{level:?}"
        );
        assert_eq!(config.model_source, ModelResolutionSource::DesignInvestigationTier);
        assert_eq!(config.effort_value, menu_effort(level), "{level:?}");
        assert_eq!(config.investigation_routing_qualifies, Some(false));
    }
}

#[test]
fn investigation_defaults_and_pins_apply_to_every_row_execution() {
    for execution in [
        ExecutionKind::ChoreImplementation,
        ExecutionKind::TaskImplementation,
        ExecutionKind::ProductDesign,
        ExecutionKind::ProjectDesign,
        ExecutionKind::InvestigationImplementation,
        ExecutionKind::RevisionImplementation,
    ] {
        for level in [
            None,
            Some(EffortLevel::Trivial),
            Some(EffortLevel::Small),
            Some(EffortLevel::Medium),
            Some(EffortLevel::Large),
            Some(EffortLevel::Max),
        ] {
            for pin in [None, Some("fable"), Some("sonnet")] {
                let config = resolve_spawn_config(
                    &SpawnResolutionInput::builder()
                        .execution_kind(&execution)
                        .reasoning(ReasoningMode::Investigation)
                        .maybe_effort_level(level)
                        .maybe_model_override(pin)
                        .build(),
                )
                .unwrap();
                let expected = pin.unwrap_or(
                    if matches!(
                        level,
                        Some(EffortLevel::Trivial | EffortLevel::Small | EffortLevel::Medium)
                    ) {
                        "opus"
                    } else {
                        "fable"
                    },
                );
                assert_eq!(config.model, expected, "{execution:?} {level:?} {pin:?}");
            }
        }
    }
}
