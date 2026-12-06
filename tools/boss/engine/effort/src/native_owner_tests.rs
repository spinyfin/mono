use super::*;
use boss_engine_driver::{AgyDriver, ClaudeDriver, CodexDriver, agy::AgyQuotaGroup};
use std::sync::Arc;

fn registry() -> DriverRegistry {
    DriverRegistry::default().with_driver("agy-3p", Arc::new(AgyDriver::new(AgyQuotaGroup::ThirdParty)))
}

#[test]
fn unpinned_claude_override_selects_its_native_owner() {
    for model in ["opus", "sonnet", "claude-opus-5-5-high"] {
        let cfg = resolve_spawn_config_in(
            &registry(),
            &SpawnResolutionInput::builder().model_override(model).build(),
        )
        .unwrap();
        assert_eq!(cfg.driver, "claude");
        assert_eq!(cfg.model, model);
        assert_eq!(cfg.model_source, ModelResolutionSource::TaskOverride);
    }
}

#[test]
fn owner_swap_keeps_engine_default_when_it_already_natively_owns_model() {
    // Register a second native owner with a lexicographically smaller slug
    // than the engine default ("claude") so overlapping native vocabularies
    // would swap if the resolver did not check the current driver first.
    let registry = registry().with_driver("aaa-claude", Arc::new(ClaudeDriver));
    let cfg = resolve_spawn_config_in(
        &registry,
        &SpawnResolutionInput::builder().model_override("opus").build(),
    )
    .unwrap();
    assert_eq!(cfg.driver, "claude");
    assert_eq!(cfg.driver_source, DriverResolutionSource::EngineDefault);
    assert_eq!(cfg.model, "opus");
}

#[test]
fn owner_swap_ignores_a_lexicographically_earlier_hosted_driver() {
    // Make the engine default incompatible so this exercises the owner swap,
    // rather than succeeding on the default Claude menu before searching.
    let registry = registry()
        .with_driver("claude", Arc::new(CodexDriver::default()))
        .with_driver("native-claude", Arc::new(ClaudeDriver));
    let cfg = resolve_spawn_config_in(
        &registry,
        &SpawnResolutionInput::builder().model_override("opus").build(),
    )
    .unwrap();
    assert_eq!(cfg.driver, "native-claude");
    assert_eq!(cfg.model, "opus");
}

#[test]
fn pinned_hosted_driver_accepts_aliases_and_preserves_captured_ids() {
    for (model, expected) in [
        ("opus", "claude-opus-5-5-high"),
        ("sonnet", "claude-sonnet-5-5-high"),
        ("claude-opus-5-5-low", "claude-opus-5-5-low"),
        ("claude-sonnet-5-5-medium", "claude-sonnet-5-5-medium"),
    ] {
        let cfg = resolve_spawn_config_in(
            &registry(),
            &SpawnResolutionInput::builder()
                .task_driver("agy-3p")
                .model_override(model)
                .effort_level(EffortLevel::Max)
                .build(),
        )
        .unwrap();
        assert_eq!(cfg.driver, "agy-3p");
        assert_eq!(cfg.driver_source, DriverResolutionSource::TaskOverride);
        assert_eq!(cfg.model_source, ModelResolutionSource::TaskOverride);
        assert_eq!(cfg.model, expected);
    }
}

#[test]
fn unsupported_hosted_model_is_an_error_without_owner_fallback() {
    for model in [
        "fable",
        "haiku",
        "gpt-6-astra",
        "gemini-4-neon",
        "claude-opus-5-5-xhigh",
    ] {
        let error = resolve_spawn_config_in(
            &registry(),
            &SpawnResolutionInput::builder()
                .task_driver("agy-3p")
                .model_override(model)
                .build(),
        )
        .unwrap_err();
        assert!(matches!(error, SpawnResolutionError::IncompatibleModel { driver, .. } if driver == "agy-3p"));
    }
    assert!(
        resolve_spawn_config_in(
            &registry(),
            &SpawnResolutionInput::builder().model_override("unknown-model").build(),
        )
        .is_err()
    );
}

#[test]
fn allocation_without_model_override_can_select_hosted_models() {
    let cfg = resolve_spawn_config_in(
        &registry(),
        &SpawnResolutionInput::builder().allocated_driver("agy-3p").build(),
    )
    .unwrap();
    assert_eq!(cfg.driver, "agy-3p");
    assert_eq!(cfg.driver_source, DriverResolutionSource::TrafficAllocation);
    assert_eq!(cfg.model, "claude-sonnet-5-5-medium");
}
