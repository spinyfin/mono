// Feature flag `client_review_guide`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the phone BoardService review-guide kill switch.
pub const CLIENT_REVIEW_GUIDE_FLAG: &str = "client_review_guide";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 493;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_REVIEW_GUIDE_FLAG,
    description: "Serve review-guide summaries on GetWorkItem and the GetReviewGuide \
         / GetReviewGuideStream RPCs to phone clients, and advertise handshake \
         capability review-guide/1. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set client_review_guide false` to omit the capability, \
         return UNIMPLEMENTED for GetReviewGuide and GetReviewGuideStream, and omit \
         WorkItem.review_guide. Opening a guide on the phone never starts generation.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_REVIEW_GUIDE_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_review_guide_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_REVIEW_GUIDE_FLAG),
            "client_review_guide must default enabled"
        );

        store.set(CLIENT_REVIEW_GUIDE_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_REVIEW_GUIDE_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_REVIEW_GUIDE_FLAG));
    }
}
