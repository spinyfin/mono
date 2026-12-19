//! App request classification and database diagnostic wiring for admission.
pub(super) use boss_rpc_read_admission::*;

#[path = "read_admission/lane.rs"]
mod lane;
pub(super) use lane::{ReadLane, read_lane};
#[path = "read_admission/view.rs"]
mod view;
pub(super) use view::{key, key_id};

pub(super) fn reply_headroom(bulk: &ReadAdmission, live: &ReadAdmission) -> usize {
    boss_rpc_read_admission::reply_headroom(bulk, live, super::session_queue::MAX_SESSION_QUEUE)
}

#[cfg(test)]
use std::{sync::Arc, time::Duration};
#[cfg(test)]
#[path = "read_admission/burst_tests.rs"]
mod burst_tests;
#[cfg(test)]
#[path = "read_admission/classification_tests.rs"]
mod classification_tests;
#[cfg(test)]
#[path = "read_admission/contention_tests.rs"]
mod contention_tests;
