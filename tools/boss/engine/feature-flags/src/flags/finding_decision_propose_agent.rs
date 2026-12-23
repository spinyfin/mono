// Feature flag `finding_decision_propose_agent`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the finding-decision short-agent-run feature flag.
pub const FINDING_DECISION_PROPOSE_AGENT_FLAG: &str = "finding_decision_propose_agent";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 245;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: FINDING_DECISION_PROPOSE_AGENT_FLAG,
    description: "Generate plain-language finding decisions via a short workspace-less agent run on the `sonnet` family alias submitting through `boss propose finding-decision`. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set finding_decision_propose_agent false` to restore the direct Messages API utility-model call at runtime.",
    category: "review",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::FINDING_DECISION_PROPOSE_AGENT_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn finding_decision_propose_agent_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(FINDING_DECISION_PROPOSE_AGENT_FLAG),
            "finding_decision_propose_agent must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == FINDING_DECISION_PROPOSE_AGENT_FLAG)
            .expect("finding_decision_propose_agent must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "review");

        store.set(FINDING_DECISION_PROPOSE_AGENT_FLAG, false).unwrap();
        assert!(!store.is_enabled(FINDING_DECISION_PROPOSE_AGENT_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(FINDING_DECISION_PROPOSE_AGENT_FLAG));
    }
}
