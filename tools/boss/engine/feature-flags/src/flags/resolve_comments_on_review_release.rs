use crate::FeatureFlagSpec;

pub const RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG: &str = "resolve_comments_on_review_release";
pub const RANK: u32 = 1041;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG,
    description: "Resolve the doc comments a revision was sent when the review of its push releases it to Review, provided its latest run completed. DEFAULT ON. Kill switch: Also gates the one-time startup repair of comments left behind by earlier releases. Kill switch: set false to leave those comments in revision until the PR merges; comments already resolved stay resolved.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_comments_on_review_release_defaults_on_and_can_be_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG));
        store.set(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG, false).unwrap();
        assert!(!store.is_enabled(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG));
        store.unset(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG).unwrap();
        assert!(store.is_enabled(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG));
    }
}
