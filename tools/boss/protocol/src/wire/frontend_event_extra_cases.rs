//! Activity-feed wire cases, split out to keep the main table under the
//! file-size limit.

use super::*;

pub(super) fn tag_cases() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "ActivityFeed",
            event: FrontendEvent::ActivityFeed {
                feed: Box::new(crate::ActivityFeed {
                    events: vec![],
                    next_cursor: None,
                }),
            },
            expected_tag: "activity_feed",
        },
        TagCase {
            label: "CandidatesList",
            event: FrontendEvent::CandidatesList {
                product_id: "prod_1".into(),
                candidates: vec![candidate_details()],
            },
            expected_tag: "candidates_list",
        },
    ]
}
