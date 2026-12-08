//! Tests for [`super`]'s conflict detection/resolution pipeline, grouped by
//! the concern each module exercises. Shared fixtures live in [`helpers`].

mod churn;
mod ci_restart_during_conflict;
mod deferral;
mod detection;
mod escalation;
mod foreign_bucket;
mod gates;
mod helpers;
mod queue_eviction;
mod rearm;
mod resolution;
mod restart;
mod retire;
mod revision;
mod stale_attempt;
mod stale_revision;
mod supersession;
mod trunk_coordination;
