use crate::FeatureFlagSpec;

pub const CODEX_CHILD_LAUNCH_MODE_FLAG: &str = "codex_child_launch_mode";
pub const RANK: u32 = 465;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CODEX_CHILD_LAUNCH_MODE_FLAG,
    description: "Show supported native Codex child launch modes in chat. DEFAULT ON. Turning off restores unknown modes on subsequent chat fetches and pushes without changing child execution or Claude reporting.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_launch_reporting_can_be_disabled_at_runtime() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(CODEX_CHILD_LAUNCH_MODE_FLAG));
        store.set(CODEX_CHILD_LAUNCH_MODE_FLAG, false).unwrap();
        assert!(!store.is_enabled(CODEX_CHILD_LAUNCH_MODE_FLAG));
    }
}
