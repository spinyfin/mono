use crate::FeatureFlagSpec;

pub const DESIGN_DOC_REVIEW_REVISION_FLAG: &str = "design_doc_review_revision";
pub const RANK: u32 = 1003;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DESIGN_DOC_REVIEW_REVISION_FLAG,
    description: "Open project designs at the submitted plan's reviewed GitHub revision before merge, including while blocked awaiting approval, and at the repository default branch after a confirmed merge. DEFAULT ON. Disable to restore the stored project branch and workspace lookup.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_switch_defaults_on_and_can_be_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(DESIGN_DOC_REVIEW_REVISION_FLAG));
        store.set(DESIGN_DOC_REVIEW_REVISION_FLAG, false).unwrap();
        assert!(!store.is_enabled(DESIGN_DOC_REVIEW_REVISION_FLAG));
        store.unset(DESIGN_DOC_REVIEW_REVISION_FLAG).unwrap();
        assert!(store.is_enabled(DESIGN_DOC_REVIEW_REVISION_FLAG));
    }
}
