//! Shared constants and worker-kind mapping for driver failure-streak alerts.
//!
//! Pre-start spawn failures are tracked in memory at a threshold of 2 (see
//! `boss_execution_contracts::PRE_START_FAILURE_STREAK_THRESHOLD`). Post-start
//! runs — executions that launched and then ended `failed`, `orphaned`, or
//! `abandoned` — are derived from durable `work_executions` history using the
//! thresholds here so the alert and progression strike suppression always
//! agree.

use boss_protocol::ExecutionKind;

/// Consecutive post-start run failures for a `(driver, worker kind)` pair,
/// with no successful run in between, at which the post-start failure-streak
/// alert fires (provided the failures also span at least
/// [`POST_START_FAILURE_STREAK_MIN_ITEMS`] distinct work items).
///
/// Calibrated from a 14-day production baseline (5,737 finished runs):
/// - Healthy pairs peaked at 3 consecutive failures (`codex` implementation);
///   every other healthy pair peaked at 2 or below.
/// - Real incidents: `agy` progression had 24 in a row (allowlist bug);
///   `codex` progression had 6 and `codex` revision implementation had 5 in a
///   row during a remote-execution outage.
///
/// 5 sits 2 above the healthy peak of 3 and still fires on both incidents.
pub const POST_START_FAILURE_STREAK_THRESHOLD: u32 = 5;

/// Minimum number of distinct work items that the failing post-start runs in a
/// streak must span before blaming the `(driver, worker kind)` pair. Keeps
/// repeated failures isolated to one broken work item from tripping a
/// fleet-level driver alert.
pub const POST_START_FAILURE_STREAK_MIN_ITEMS: usize = 2;

/// Display label from the shared permission-posture mapping.
pub fn worker_kind_label_for_execution(kind: &ExecutionKind) -> &'static str {
    crate::worker_kind::worker_kind_for_execution(kind).label()
}

/// SQL `CASE` expression mapping `work_executions.kind` column `column` to its
/// worker-kind label (`standard`, `reviewer`, `triage`, `answer-agent`,
/// `review-guide`, `progression`). Generated from [`ExecutionKind::ALL`] and
/// [`worker_kind_label_for_execution`] so SQL and Rust cannot drift.
pub fn worker_kind_label_sql(column: &str) -> String {
    let arms = ExecutionKind::ALL
        .iter()
        .map(|kind| {
            format!(
                "WHEN '{}' THEN '{}'",
                kind.as_str(),
                worker_kind_label_for_execution(kind)
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("CASE {column} {arms} ELSE {column} END")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_mapping_covers_every_execution_kind() {
        let sql = worker_kind_label_sql("x.kind");
        for kind in ExecutionKind::ALL {
            let expected_arm = format!(
                "WHEN '{}' THEN '{}'",
                kind.as_str(),
                worker_kind_label_for_execution(kind)
            );
            assert!(sql.contains(&expected_arm), "missing arm {expected_arm} in {sql}");
        }
    }
}
