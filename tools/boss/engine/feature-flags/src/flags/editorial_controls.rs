// Feature flag `editorial_controls`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 40;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "editorial_controls",
    description: "Enable editorial controls for agent-authored PRs and GitHub comments: injects the \
         [editorial-rules] block into worker prompts, and gates the PreToolUse \
         editorial evaluation path so `editorial_actions` audit rows are only written when \
         this flag is on. Does NOT block or enforce anything — no PreToolUse \
         hook currently blocks a gh pr|issue call, so a deny verdict is advisory only; \
         building that enforcement is separate, deferred work. With the flag off there is \
         no editorial telemetry at all. DEFAULT OFF — set to true to opt in. Kill switch: \
         set to false to make every editorial surface (prompt injection and audit writes) \
         a no-op without a rebuild.",
    category: "editorial",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn editorial_controls_defaults_off() {
        // The editorial_controls flag must default to false (kill switch is off by
        // default — operator opts in rather than having to turn it off under fire).
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            !store.is_enabled("editorial_controls"),
            "editorial_controls must default to disabled",
        );
        let snap = store.snapshot_all(None);
        let editorial = snap
            .iter()
            .find(|s| s.name == "editorial_controls")
            .expect("editorial_controls must be in registry");
        assert!(
            !editorial.default_enabled,
            "editorial_controls default_enabled must be false"
        );
        assert!(
            !editorial.enabled,
            "editorial_controls enabled must be false with no override"
        );
        assert_eq!(editorial.category, "editorial");
    }

    #[test]
    fn editorial_controls_can_be_enabled_via_store() {
        // Verify that the flag can be toggled on through the store (normal opt-in path).
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("editorial_controls"));
        store.set("editorial_controls", true).unwrap();
        assert!(store.is_enabled("editorial_controls"));
        // Persists across a fresh store on the same file.
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("editorial_controls"));
    }
}
