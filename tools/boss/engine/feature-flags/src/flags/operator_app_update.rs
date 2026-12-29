// Feature flag `operator_app_update`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the `bossctl update` kill switch for the macOS app.
pub const OPERATOR_APP_UPDATE_FLAG: &str = "operator_app_update";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 496;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPERATOR_APP_UPDATE_FLAG,
    description: "Allow bossctl update to ask the macOS app to check, download, \
        install, and restart into a new Boss release. DEFAULT ON. Kill switch: \
        set false with `bossctl flags set operator_app_update off` to return \
        disabled-by-flag without starting an update.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::OPERATOR_APP_UPDATE_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn operator_app_update_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(OPERATOR_APP_UPDATE_FLAG),
            "operator_app_update must default enabled"
        );

        store.set(OPERATOR_APP_UPDATE_FLAG, false).unwrap();
        assert!(!store.is_enabled(OPERATOR_APP_UPDATE_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(OPERATOR_APP_UPDATE_FLAG));
    }
}
