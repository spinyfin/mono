// Feature flag `client_work_item_document`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the phone BoardService work-item document kill switch.
pub const CLIENT_WORK_ITEM_DOCUMENT_FLAG: &str = "client_work_item_document";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 494;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_WORK_ITEM_DOCUMENT_FLAG,
    description: "Serve a work item's document to phone clients over \
         GetWorkItemDocumentStream, reading it from GitHub on each request, name it and \
         the reason for a missing review guide on GetWorkItem, and advertise handshake \
         capability work-item-document/1. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set client_work_item_document false` to omit the capability, \
         return UNIMPLEMENTED for GetWorkItemDocumentStream, and omit WorkItem.document \
         and WorkItem.review_guide_absence_reason.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_WORK_ITEM_DOCUMENT_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_work_item_document_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG));

        store.set(CLIENT_WORK_ITEM_DOCUMENT_FLAG, false).unwrap();
        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_WORK_ITEM_DOCUMENT_FLAG));
    }
}
