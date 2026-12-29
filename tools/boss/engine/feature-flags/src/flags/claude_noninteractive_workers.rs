// Feature flag `claude_noninteractive_workers`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the Claude unattended launch flag.
pub const CLAUDE_NONINTERACTIVE_WORKERS_FLAG: &str = "claude_noninteractive_workers";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 236;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLAUDE_NONINTERACTIVE_WORKERS_FLAG,
    description: "Disable Claude worker plan/content panels, official language server plugins, interactive prompts, surveys, and automatic updates. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set claude_noninteractive_workers false` to disable \
         suppression for subsequent launches; running workers keep their launch configuration.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLAUDE_NONINTERACTIVE_WORKERS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn claude_noninteractive_workers_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLAUDE_NONINTERACTIVE_WORKERS_FLAG),
            "claude_noninteractive_workers must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == CLAUDE_NONINTERACTIVE_WORKERS_FLAG)
            .expect("claude_noninteractive_workers must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "worker-isolation");

        store.set(CLAUDE_NONINTERACTIVE_WORKERS_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLAUDE_NONINTERACTIVE_WORKERS_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(CLAUDE_NONINTERACTIVE_WORKERS_FLAG));
    }
}
