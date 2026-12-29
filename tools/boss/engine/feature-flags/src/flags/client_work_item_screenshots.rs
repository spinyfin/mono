// Feature flag `client_work_item_screenshots`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the phone BoardService screenshot-evidence kill switch.
pub const CLIENT_WORK_ITEM_SCREENSHOTS_FLAG: &str = "client_work_item_screenshots";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 496;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_WORK_ITEM_SCREENSHOTS_FLAG,
    description: "Serve a task's screenshot evidence to phone clients through \
         ListWorkItemScreenshots / GetWorkItemScreenshot, set WorkItem.screenshots_available, \
         and advertise handshake capability work-item-screenshots/1. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set client_work_item_screenshots false` \
         to omit the capability and refuse both calls without affecting the Mac app.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_WORK_ITEM_SCREENSHOTS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_work_item_screenshots_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG),
            "client_work_item_screenshots must default enabled"
        );

        store.set(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG));
    }
}
