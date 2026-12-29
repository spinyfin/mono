use super::*;
use crate::test_support::{StubDriver, stub_descriptor};
use crate::{CapabilitySet, DriverRuntimeState, HARNESS_CODEX};

fn stub(harness: &'static str) -> Arc<dyn AgentDriver> {
    Arc::new(
        StubDriver::new(
            crate::DriverDescriptor {
                name: "bedrock",
                harness,
                ..stub_descriptor()
            },
            CapabilitySet::new([]),
        )
        .with_hooks_in_worker_settings(true),
    )
}

fn registry() -> DriverRegistry {
    DriverRegistry {
        drivers: HashMap::new(),
        alternate_harnesses: HashMap::new(),
        guard_only_drivers: HashMap::new(),
    }
}

#[test]
fn recorded_harness_and_launch_arc_survive_active_replacement_and_rollback() {
    let codex = stub(HARNESS_CODEX);
    let acp = stub("test-acp");
    let registry = registry()
        .with_driver("bedrock", codex.clone())
        .with_alternate_harness("bedrock", acp.clone());
    let launching = registry.require("bedrock").unwrap();
    let legacy = DriverRuntimeState::new(serde_json::json!({"codex_home": "/retained/run"}));
    let modern = DriverRuntimeState::new(serde_json::json!({"harness": "test-acp"}));
    let registry = registry.with_driver("bedrock", acp.clone());
    assert!(Arc::ptr_eq(registry.get("bedrock").unwrap(), &acp));
    assert!(Arc::ptr_eq(&launching, &codex));
    assert!(Arc::ptr_eq(
        &registry.require_for_runtime_state("bedrock", Some(&legacy)).unwrap(),
        &codex,
    ));
    let registry = registry.with_driver("bedrock", codex.clone());
    assert!(Arc::ptr_eq(registry.get("bedrock").unwrap(), &codex));
    assert!(Arc::ptr_eq(
        &registry.require_for_runtime_state("bedrock", Some(&modern)).unwrap(),
        &acp,
    ));
}

#[test]
fn explicit_harness_wins_over_legacy_state_and_unknown_harness_fails_closed() {
    let acp = stub("test-acp");
    let registry = registry()
        .with_driver("bedrock", stub(HARNESS_CODEX))
        .with_alternate_harness("bedrock", acp.clone());
    let state = DriverRuntimeState::new(serde_json::json!({
        "harness": "test-acp", "codex_home": "/retained/legacy"
    }));
    assert!(Arc::ptr_eq(
        &registry.require_for_runtime_state("bedrock", Some(&state)).unwrap(),
        &acp,
    ));
    for harness in ["unregistered", ""] {
        let state = DriverRuntimeState::new(serde_json::json!({
            "harness": harness, "codex_home": "/retained/legacy"
        }));
        assert!(registry.require_for_runtime_state("bedrock", Some(&state)).is_err());
    }
    assert!(registry.require_for_harness("unknown", HARNESS_CODEX).is_err());
}

#[test]
fn unstamped_state_uses_active_or_guard_only_driver() {
    let codex = stub(HARNESS_CODEX);
    let mut registry = registry().with_driver("bedrock", codex.clone());
    registry.guard_only_drivers.insert("retired", codex.clone());
    for slug in ["bedrock", "retired"] {
        for state in [None, Some(DriverRuntimeState::new(serde_json::json!({})))] {
            assert!(Arc::ptr_eq(
                &registry.require_for_runtime_state(slug, state.as_ref()).unwrap(),
                &codex,
            ));
        }
    }
    assert!(registry.require("retired").is_err());
}

#[test]
fn alternate_only_entry_does_not_enable_dispatch() {
    let acp = stub("test-acp");
    let registry = registry().with_alternate_harness("bedrock", acp.clone());
    assert!(registry.get("bedrock").is_none());
    assert!(registry.require("bedrock").is_err());
    assert!(registry.resolver("bedrock").is_none());
    assert!(!registry.slugs().any(|slug| slug == "bedrock"));
    assert!(Arc::ptr_eq(
        &registry.require_for_harness("bedrock", "test-acp").unwrap(),
        &acp
    ));
}

#[test]
fn retired_codex_bedrock_rows_use_the_opencode_driver_and_unknown_harnesses_fail_closed() {
    let registry = DriverRegistry::default();
    let opencode = registry.require("bedrock").unwrap();
    assert_eq!(opencode.descriptor().harness, crate::HARNESS_OPENCODE);
    let legacy = DriverRuntimeState::new(serde_json::json!({"codex_home": "/retained/run"}));
    assert!(Arc::ptr_eq(
        &registry.require_for_runtime_state("bedrock", Some(&legacy)).unwrap(),
        &opencode,
    ));
    let stamped = DriverRuntimeState::new(serde_json::json!({"harness": crate::HARNESS_OPENCODE}));
    assert!(Arc::ptr_eq(
        &registry.require_for_runtime_state("bedrock", Some(&stamped)).unwrap(),
        &opencode,
    ));
    let unknown = DriverRuntimeState::new(serde_json::json!({"harness": "unregistered"}));
    assert!(registry.require_for_runtime_state("bedrock", Some(&unknown)).is_err());
    let unknown_codex = DriverRuntimeState::new(serde_json::json!({"harness": "unregistered"}));
    assert!(
        registry
            .require_for_runtime_state("codex", Some(&unknown_codex))
            .is_err()
    );
}

#[test]
fn every_registered_driver_gives_its_pane_a_readable_conversation() {
    let registry = DriverRegistry::default();
    let drivers = registry
        .drivers
        .values()
        .chain(registry.guard_only_drivers.values())
        .chain(registry.alternate_harnesses.values().flat_map(HashMap::values));
    for driver in drivers {
        let descriptor = driver.descriptor();
        let name = format!("driver '{}' (harness {})", descriptor.name, descriptor.harness);
        let conversation = driver.pane_conversation("exec_pane").unwrap_or_else(|| {
            panic!(
                "{name} declares neither a terminal interface nor a conversation feed; \
                 override AgentDriver::pane_conversation"
            )
        });
        // An ACP worker sits behind `boss-agent-host`, which prints nothing.
        let hosted = driver.probe() == crate::ProbeDelivery::AcpPrompt;
        match conversation {
            crate::PaneConversation::TerminalInterface => {
                assert!(!hosted, "{name} is agent-hosted, so its pane has no terminal interface");
            }
            crate::PaneConversation::ConversationFeed { journal, .. } => {
                assert!(journal.is_some(), "{name} declares a feed without a journal to read");
            }
        }
    }
}
