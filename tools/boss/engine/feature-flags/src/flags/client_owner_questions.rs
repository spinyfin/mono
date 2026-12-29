// Feature flag `client_owner_questions`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the phone BoardService open owner-questions kill switch.
pub const CLIENT_OWNER_QUESTIONS_FLAG: &str = "client_owner_questions";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 495;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_OWNER_QUESTIONS_FLAG,
    description: "Serve NAVIGATOR_SECTION_NEEDS_ATTENTION cards, compact \
         NavigatorCard.owner_questions summaries, and full \
         WorkItem.owner_questions to phone clients, and advertise handshake \
         capability owner-questions/1. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set client_owner_questions false` to omit the \
         capability, omit Needs Attention cards and owner-question summaries \
         from WatchNavigator frames, and omit owner-question fields from \
         GetWorkItem without affecting the Mac app.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_OWNER_QUESTIONS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_owner_questions_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG),
            "client_owner_questions must default enabled"
        );

        store.set(CLIENT_OWNER_QUESTIONS_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_OWNER_QUESTIONS_FLAG));
    }
}
