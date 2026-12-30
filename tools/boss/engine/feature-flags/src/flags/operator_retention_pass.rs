// Feature flag `operator_retention_pass`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the on-demand operator retention-pass kill switch.
pub const OPERATOR_RETENTION_PASS_FLAG: &str = "operator_retention_pass";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 496;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPERATOR_RETENTION_PASS_FLAG,
    description: "Run on-demand executions prune and home/attachment sweeps in the engine, \
        serialized with the hourly retention passes. DEFAULT ON. Kill switch: set false with \
        `bossctl flags set operator_retention_pass off` so RunRetentionPass answers \
        disabled-by-flag and bossctl runs the pass in its own process as before.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::OPERATOR_RETENTION_PASS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn operator_retention_pass_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(OPERATOR_RETENTION_PASS_FLAG),
            "operator_retention_pass must default enabled"
        );

        store.set(OPERATOR_RETENTION_PASS_FLAG, false).unwrap();
        assert!(!store.is_enabled(OPERATOR_RETENTION_PASS_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(OPERATOR_RETENTION_PASS_FLAG));
    }
}
