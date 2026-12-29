use crate::FeatureFlagSpec;

pub const AUTO_COMMENT_REVISION_FLAG: &str = "auto_comment_revision";
pub const RANK: u32 = 2016;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AUTO_COMMENT_REVISION_FLAG,
    description: "Automatically create a revision (or chore) for each document comment classified as a revision. DEFAULT ON. Kill switch: set false to leave classified revision comments waiting for an explicit Revise or Retry click; review-guide comments always accumulate for Revise PR.",
    category: "comments",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_comment_revision_defaults_on_and_can_be_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(AUTO_COMMENT_REVISION_FLAG));
        store.set(AUTO_COMMENT_REVISION_FLAG, false).unwrap();
        assert!(!store.is_enabled(AUTO_COMMENT_REVISION_FLAG));
        store.unset(AUTO_COMMENT_REVISION_FLAG).unwrap();
        assert!(store.is_enabled(AUTO_COMMENT_REVISION_FLAG));
    }
}
