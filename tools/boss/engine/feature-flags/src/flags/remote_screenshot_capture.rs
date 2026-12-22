// Feature flag `remote_screenshot_capture`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the remote screenshot capture kill switch.
pub const REMOTE_SCREENSHOT_CAPTURE_FLAG: &str = "remote_screenshot_capture";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1100;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REMOTE_SCREENSHOT_CAPTURE_FLAG,
    description: "Admit new remote screenshot capture jobs and probe fleet host \
         health. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set remote_screenshot_capture false` to stop new remote \
         admissions and health probing without a code change or DB edit. Status, \
         cancel and cleanup for existing jobs keep working. Off never launches a \
         local capture.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::tests::make_store;

    #[test]
    fn defaults_on_and_can_be_disabled() {
        let dir = TempDir::new().unwrap();
        let store = make_store(&dir);
        assert!(store.is_enabled(REMOTE_SCREENSHOT_CAPTURE_FLAG));
        store.set(REMOTE_SCREENSHOT_CAPTURE_FLAG, false).unwrap();
        assert!(!store.is_enabled(REMOTE_SCREENSHOT_CAPTURE_FLAG));
    }
}
