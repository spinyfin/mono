use crate::FeatureFlagSpec;

pub const DOC_LINK_DOC_ONLY_PRS_FLAG: &str = "doc_link_doc_only_prs";
pub const RANK: u32 = 347;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: DOC_LINK_DOC_ONLY_PRS_FLAG,
    description: "Attach the changed document as a work item's doc link when its PR changes exclusively Markdown (.md) files (the same classification that skips automatic review guides), whatever the item's kind or the doc's directory. DEFAULT ON. Disable to restore doc links only for docs under docs/designs, docs/design-docs, docs/investigations, and docs/postmortems.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_link_doc_only_prs_defaults_on_and_can_be_disabled() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(DOC_LINK_DOC_ONLY_PRS_FLAG));
        store.set(DOC_LINK_DOC_ONLY_PRS_FLAG, false).unwrap();
        assert!(!store.is_enabled(DOC_LINK_DOC_ONLY_PRS_FLAG));
        store.unset(DOC_LINK_DOC_ONLY_PRS_FLAG).unwrap();
        assert!(store.is_enabled(DOC_LINK_DOC_ONLY_PRS_FLAG));
    }
}
