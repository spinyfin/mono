// Feature flag `client_answer_owner_questions`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the phone BoardService AnswerOwnerQuestion kill switch.
pub const CLIENT_ANSWER_OWNER_QUESTIONS_FLAG: &str = "client_answer_owner_questions";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 496;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_ANSWER_OWNER_QUESTIONS_FLAG,
    description: "Serve BoardService.AnswerOwnerQuestion to phone clients and \
         advertise handshake capability answer-owner-questions/1. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set client_answer_owner_questions \
         false` to omit the capability and return UNIMPLEMENTED for \
         AnswerOwnerQuestion without affecting the Mac app. Open questions stay \
         visible; the phone shows Answer on your Mac.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_ANSWER_OWNER_QUESTIONS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_answer_owner_questions_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG),
            "client_answer_owner_questions must default enabled"
        );

        store.set(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG));
    }
}
