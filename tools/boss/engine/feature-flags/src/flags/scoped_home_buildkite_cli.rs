// Feature flag `scoped_home_buildkite_cli`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the scoped-HOME Buildkite CLI configuration delegate flag.
pub const SCOPED_HOME_BUILDKITE_CLI_FLAG: &str = "scoped_home_buildkite_cli";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 237;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SCOPED_HOME_BUILDKITE_CLI_FLAG,
    description: "Link the host Buildkite CLI configuration (`~/.config/bk.yaml`, or \
         `$XDG_CONFIG_HOME/bk.yaml`) into each newly provisioned scoped worker HOME (Antigravity, \
         Grok, Kiro, OpenCode), so `bk` in those workers authenticates the same way it does for Claude and \
         Codex workers that use the real HOME. The delegate is a symlink to the host file; no token \
         is copied. DEFAULT ON. Kill switch: set false with `bossctl flags set \
         scoped_home_buildkite_cli false` to stop adding the link to homes provisioned from then \
         on, without a restart.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::SCOPED_HOME_BUILDKITE_CLI_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn scoped_home_buildkite_cli_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(SCOPED_HOME_BUILDKITE_CLI_FLAG));
        store.set(SCOPED_HOME_BUILDKITE_CLI_FLAG, false).unwrap();
        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert!(!reloaded.is_enabled(SCOPED_HOME_BUILDKITE_CLI_FLAG));
    }
}
