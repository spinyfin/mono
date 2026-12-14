use crate::FeatureFlagSpec;

pub const REVIEW_GUIDE_DOC_ONLY_FILES_FLAG: &str = "review_guide_doc_only_files";
pub const RANK: u32 = 347;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_GUIDE_DOC_ONLY_FILES_FLAG,
    description: "Skip automatic review guides only when the captured PR comparison changes exclusively Markdown (.md) files. DEFAULT ON. Disable to restore design/investigation-kind skipping for capture, generation, and card eligibility.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_guide_doc_only_files_defaults_on_and_can_be_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(REVIEW_GUIDE_DOC_ONLY_FILES_FLAG));
        store.set(REVIEW_GUIDE_DOC_ONLY_FILES_FLAG, false).unwrap();
        assert!(!store.is_enabled(REVIEW_GUIDE_DOC_ONLY_FILES_FLAG));
        store.unset(REVIEW_GUIDE_DOC_ONLY_FILES_FLAG).unwrap();
        assert!(store.is_enabled(REVIEW_GUIDE_DOC_ONLY_FILES_FLAG));
    }
}
