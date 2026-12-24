//! Kill switch for where a Review card that waits on a person is grouped.
use crate::FeatureFlagSpec;

pub const REVIEW_WAITING_ON_PERSON_IN_READY_FLAG: &str = "review_waiting_on_person_in_ready";

pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: REVIEW_WAITING_ON_PERSON_IN_READY_FLAG,
    description: "Show Review cards that wait on a person in Ready or Needs Attention instead of Pending, \
                  including findings held for an owner decision, and never auto-settle a merge request on them.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
