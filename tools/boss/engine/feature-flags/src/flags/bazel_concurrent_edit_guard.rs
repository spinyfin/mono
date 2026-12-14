// Feature flag `bazel_concurrent_edit_guard`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the PreToolUse guard that blocks workspace edits while a Bazel command holds the workspace lock.
pub const BAZEL_CONCURRENT_EDIT_GUARD_FLAG: &str = "bazel_concurrent_edit_guard";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 236;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BAZEL_CONCURRENT_EDIT_GUARD_FLAG,
    description: "Refuse workspace-mutating tool calls (`Edit`, `Write`, `MultiEdit`, \
         `NotebookEdit`, `apply_patch`, formatters, working-copy VCS rewrites, and file-writing \
         shell redirections/placements) inside a Bazel workspace while a Bazel client holds that \
         workspace's `<output_base>/lock`, preventing concurrent source edits from corrupting \
         in-flight compressed remote uploads (`REMOTE_ERROR`). Read-only tools, `propose wait`, \
         `kill`, sibling workspaces, and `/tmp` or scratch writes stay allowed. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set bazel_concurrent_edit_guard false` to \
         disable the guard at runtime with no code change, DB edit, or worker restart.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BAZEL_CONCURRENT_EDIT_GUARD_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn bazel_concurrent_edit_guard_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(BAZEL_CONCURRENT_EDIT_GUARD_FLAG),
            "bazel_concurrent_edit_guard must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == BAZEL_CONCURRENT_EDIT_GUARD_FLAG)
            .expect("bazel_concurrent_edit_guard must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "worker-isolation");

        store.set(BAZEL_CONCURRENT_EDIT_GUARD_FLAG, false).unwrap();
        assert!(!store.is_enabled(BAZEL_CONCURRENT_EDIT_GUARD_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(BAZEL_CONCURRENT_EDIT_GUARD_FLAG));
    }
}
