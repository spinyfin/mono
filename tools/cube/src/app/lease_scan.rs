//! Candidate ordering and exponential probe-failure backoff for the
//! lease-time health scan.
//!
//! Lease health scans record consecutive `jj status` timeouts and errors on
//! free workspaces and skip those workspaces until an exponential backoff
//! expires (5m, 10m, …, capped at 6h). Background reconcile and an explicit
//! `--prefer` still reach them. Two runtime switches restore the previous
//! behaviour: `lease-probe-backoff` and `lease-mru-ordering` (config or
//! `CUBE_POOL_LEASE_*` env).
//!
//! Eligible free workspaces are scanned most-recently-released first so a
//! current working copy is tried before an older one whose `jj status` has
//! to catch up. Workspaces that share `last_activity_at_epoch_s` are rotated
//! with a persisted per-repo cursor so repeated leases do not always start
//! at the lowest `workspace_id`.
//!
//! This module owns:
//! - exponential backoff durations and the predicate that checks whether a
//!   workspace is currently backed off;
//! - whether a probe error is the scan's remaining wall-clock budget running
//!   out rather than this workspace failing on its own;
//! - MRU ordering with the persisted per-repo rotation cursor, matching the
//!   dirty-revalidation and lease-reclaim cursors.

use crate::app::errors::Result;
use crate::store::Store;
use crate::{audit, config};
use std::path::Path;

use std::time::{Duration, Instant};

use crate::app::errors::CubeError;
use crate::metadata::WorkspaceRecord;

/// Initial backoff after a single lease-time health probe timeout or error:
/// five minutes. Long enough for a lease burst or transient load spike to
/// route around the workspace; short enough that a one-off hiccup self-heals
/// quickly even before the next background reconcile pass.
pub(super) const PROBE_BACKOFF_INITIAL_SECS: i64 = 5 * 60;

/// Maximum exponential backoff for a workspace whose lease health probes keep
/// timing out or erroring: six hours.
pub(super) const PROBE_BACKOFF_MAX_SECS: i64 = 6 * 60 * 60;

/// `pool_metadata` key prefix for the per-repo cursor that breaks ties among
/// free workspaces with equal `last_activity_at_epoch_s`.
const FREE_HEALTH_CURSOR_KEY_PREFIX: &str = "free_health_cursor:";

pub(super) fn free_health_cursor_key(repo: &str) -> String {
    format!("{FREE_HEALTH_CURSOR_KEY_PREFIX}{repo}")
}

/// Exponential backoff duration (seconds) for `failures` consecutive probe
/// failures: 5m, 10m, 20m, 40m, 80m, 160m, capped at 6h.
pub(super) fn probe_backoff_secs(failures: u32) -> i64 {
    if failures == 0 {
        return 0;
    }
    let shift = failures.saturating_sub(1).min(16);
    PROBE_BACKOFF_INITIAL_SECS
        .saturating_mul(1_i64 << shift)
        .min(PROBE_BACKOFF_MAX_SECS)
}

/// Whether `record` is currently skipped by lease health scans due to recent
/// probe timeouts or errors.
pub(super) fn is_probe_backed_off(record: &WorkspaceRecord, now_epoch_s: i64) -> bool {
    record
        .probe_backoff_until_epoch_s
        .is_some_and(|until| now_epoch_s < until)
}

/// Per-candidate probe deadline for a lease health scan: the earlier of the
/// remaining scan budget and `now + probe_budget`.
///
/// The second return value is `true` when the scan deadline is the binding
/// bound. A `CommandTimedOut` under that clamp is the scan running out of
/// time, not this workspace exceeding its own probe budget.
pub(super) fn lease_probe_deadline(now: Instant, scan_deadline: Instant, probe_budget: Duration) -> (Instant, bool) {
    let unclamped = now.checked_add(probe_budget).unwrap_or(scan_deadline);
    (scan_deadline.min(unclamped), unclamped > scan_deadline)
}

/// Whether a health-probe error is the scan's remaining wall-clock budget
/// running out, rather than this workspace failing on its own.
pub(super) fn probe_error_is_scan_budget_exhaustion(err: &CubeError, scan_deadline_clamped: bool) -> bool {
    matches!(err, CubeError::DeadlineExceeded { .. })
        || (scan_deadline_clamped && matches!(err, CubeError::CommandTimedOut { .. }))
}

/// Stop the lease health scan only when the *scan* budget is gone. A per-probe
/// deadline that expires while the scan still has time is this workspace being
/// slow: record its backoff and look at later candidates.
pub(super) fn scan_should_truncate(err: &CubeError, scan_deadline: Instant, scan_deadline_clamped: bool) -> bool {
    Instant::now() >= scan_deadline
        || (scan_deadline_clamped
            && matches!(
                err,
                CubeError::DeadlineExceeded { .. } | CubeError::CommandTimedOut { .. }
            ))
}

/// Order eligible free workspaces for lease health scanning:
///
/// 1. Most recently active/released first (`last_activity_at_epoch_s`
///    descending, with `None` — never leased since discovery — after any
///    recorded timestamp). Recently released workspaces have current working
///    copies so `jj status` completes quickly.
/// 2. Ties (workspaces sharing the same `last_activity_at_epoch_s`, including
///    all `None`) are sorted canonically by `workspace_id` and rotated left
///    by `cursor` so repeated leases do not always start at the lowest id.
pub(super) fn order_effective_free<'a>(records: &[&'a WorkspaceRecord], cursor: i64) -> Vec<&'a WorkspaceRecord> {
    let mut ordered: Vec<&'a WorkspaceRecord> = records.to_vec();
    ordered.sort_by(|a, b| {
        b.last_activity_at_epoch_s
            .cmp(&a.last_activity_at_epoch_s)
            .then_with(|| a.workspace_id.cmp(&b.workspace_id))
    });

    let mut group_start = 0;
    while group_start < ordered.len() {
        let activity = ordered[group_start].last_activity_at_epoch_s;
        let mut group_end = group_start + 1;
        while group_end < ordered.len() && ordered[group_end].last_activity_at_epoch_s == activity {
            group_end += 1;
        }
        let group_len = group_end - group_start;
        if group_len > 1 {
            let offset = cursor.rem_euclid(group_len as i64) as usize;
            ordered[group_start..group_end].rotate_left(offset);
        }
        group_start = group_end;
    }

    ordered
}

/// Advance the persisted free-scan tiebreak cursor by the number of
/// effective-free candidates genuinely probed (excluding explicit `--prefer`).
pub(super) fn advance_free_cursor(cursor: i64, probed: usize) -> i64 {
    cursor.saturating_add(probed as i64)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use crate::app::errors::CubeError;
    use crate::metadata::{WorkspaceRecord, WorkspaceState};

    use super::*;

    fn free_record(id: &str, last_activity: Option<i64>, backoff_until: Option<i64>) -> WorkspaceRecord {
        WorkspaceRecord {
            repo: "mono".to_string(),
            workspace_id: id.to_string(),
            workspace_path: PathBuf::from(format!("/ws/{id}")),
            state: WorkspaceState::Free,
            lease_id: None,
            holder: None,
            task: None,
            leased_at_epoch_s: None,
            lease_expires_at_epoch_s: None,
            head_commit: None,
            last_release_reason: None,
            health_status: None,
            unhealthy_since_epoch_s: None,
            last_holder: None,
            last_task: None,
            last_activity_at_epoch_s: last_activity,
            lease_generation: 0,
            probe_failures: u32::from(backoff_until.is_some()),
            probe_backoff_until_epoch_s: backoff_until,
        }
    }

    #[test]
    fn probe_backoff_grows_exponentially_and_caps() {
        assert_eq!(probe_backoff_secs(0), 0);
        assert_eq!(probe_backoff_secs(1), 300);
        assert_eq!(probe_backoff_secs(2), 600);
        assert_eq!(probe_backoff_secs(3), 1_200);
        assert_eq!(probe_backoff_secs(4), 2_400);
        assert_eq!(probe_backoff_secs(5), 4_800);
        assert_eq!(probe_backoff_secs(6), 9_600);
        assert_eq!(probe_backoff_secs(7), 19_200);
        assert_eq!(probe_backoff_secs(8), PROBE_BACKOFF_MAX_SECS);
        assert_eq!(probe_backoff_secs(u32::MAX), PROBE_BACKOFF_MAX_SECS);
    }

    #[test]
    fn is_probe_backed_off_respects_deadline() {
        let none = free_record("w1", None, None);
        assert!(!is_probe_backed_off(&none, 1_000));

        let active = free_record("w2", None, Some(1_300));
        assert!(is_probe_backed_off(&active, 1_000));
        assert!(is_probe_backed_off(&active, 1_299));
        assert!(!is_probe_backed_off(&active, 1_300));
        assert!(!is_probe_backed_off(&active, 1_500));
    }

    #[test]
    fn order_effective_free_prefers_most_recently_active_first() {
        let rows = [
            free_record("mono-agent-001", Some(100), None),
            free_record("mono-agent-002", None, None),
            free_record("mono-agent-003", Some(500), None),
            free_record("mono-agent-004", Some(300), None),
        ];
        let refs: Vec<&WorkspaceRecord> = rows.iter().collect();
        let ordered: Vec<&str> = order_effective_free(&refs, 0)
            .into_iter()
            .map(|r| r.workspace_id.as_str())
            .collect();
        assert_eq!(
            ordered,
            vec!["mono-agent-003", "mono-agent-004", "mono-agent-001", "mono-agent-002"]
        );
    }

    #[test]
    fn order_effective_free_rotates_within_ties_without_reordering_mru_tiers() {
        let rows = [
            free_record("mono-agent-001", Some(200), None),
            free_record("mono-agent-002", Some(200), None),
            free_record("mono-agent-003", Some(200), None),
            free_record("mono-agent-004", None, None),
            free_record("mono-agent-005", None, None),
            free_record("mono-agent-006", Some(500), None),
        ];
        let refs: Vec<&WorkspaceRecord> = rows.iter().collect();

        let ids_at = |cursor: i64| -> Vec<&str> {
            order_effective_free(&refs, cursor)
                .into_iter()
                .map(|r| r.workspace_id.as_str())
                .collect()
        };

        assert_eq!(
            ids_at(0),
            vec![
                "mono-agent-006",
                "mono-agent-001",
                "mono-agent-002",
                "mono-agent-003",
                "mono-agent-004",
                "mono-agent-005",
            ]
        );
        assert_eq!(
            ids_at(1),
            vec![
                "mono-agent-006",
                "mono-agent-002",
                "mono-agent-003",
                "mono-agent-001",
                "mono-agent-005",
                "mono-agent-004",
            ]
        );
        assert_eq!(
            ids_at(2),
            vec![
                "mono-agent-006",
                "mono-agent-003",
                "mono-agent-001",
                "mono-agent-002",
                "mono-agent-004",
                "mono-agent-005",
            ]
        );
    }

    #[test]
    fn lease_probe_deadline_reports_when_the_scan_bound_clamps() {
        let now = Instant::now();
        let probe = Duration::from_secs(3);

        let (deadline, clamped) = lease_probe_deadline(now, now + Duration::from_secs(5), probe);
        assert!(!clamped);
        assert_eq!(deadline, now + probe);

        let scan = now + Duration::from_secs(2);
        let (deadline, clamped) = lease_probe_deadline(now, scan, probe);
        assert!(clamped);
        assert_eq!(deadline, scan);
    }

    #[test]
    fn probe_error_is_scan_budget_exhaustion_covers_deadline_and_clamped_timeout() {
        let deadline = CubeError::DeadlineExceeded {
            program: "jj".to_string(),
            args: vec!["status".to_string()],
        };
        let timed_out = CubeError::CommandTimedOut {
            program: "jj".to_string(),
            args: vec!["status".to_string()],
            timeout_secs: 2,
        };
        let failed = CubeError::CommandFailed {
            program: "jj".to_string(),
            args: vec!["status".to_string()],
            status: Some(1),
            stderr: "boom".to_string(),
        };

        assert!(probe_error_is_scan_budget_exhaustion(&deadline, false));
        assert!(probe_error_is_scan_budget_exhaustion(&deadline, true));
        assert!(!probe_error_is_scan_budget_exhaustion(&timed_out, false));
        assert!(probe_error_is_scan_budget_exhaustion(&timed_out, true));
        assert!(!probe_error_is_scan_budget_exhaustion(&failed, true));

        let future = Instant::now() + Duration::from_secs(30);
        assert!(
            !scan_should_truncate(&deadline, future, false),
            "a per-probe deadline must not stop the scan while time remains"
        );
        assert!(scan_should_truncate(&deadline, future, true));
        assert!(!scan_should_truncate(&timed_out, future, false));
        assert!(scan_should_truncate(&timed_out, future, true));
        assert!(!scan_should_truncate(&failed, future, true));
        assert!(scan_should_truncate(&failed, Instant::now(), false));
    }
}

/// Gates for [`maybe_record_probe_timeout`]: backoff must be on, the probe
/// must have had the full 3-second lease health probe budget, and the initial
/// backoff duration comes from pool config.
pub(super) struct ProbeBackoffGate {
    pub(super) enabled: bool,
    pub(super) granted_full_budget: bool,
    pub(super) initial_secs: i64,
}

/// Record probe-timeout backoff only when the probe was granted the full
/// 3-second lease health probe budget. A probe clipped by the scan deadline is a
/// skip, not evidence the workspace is slow. `CommandTimedOut` is the
/// workspace using its own budget; `DeadlineExceeded` is the scan/probe
/// deadline firing without a timed-out subprocess.
pub(super) fn maybe_record_probe_timeout(
    store: &mut Store,
    database_path: Option<&Path>,
    repo: &str,
    workspace_id: &str,
    now_epoch_s: i64,
    gate: ProbeBackoffGate,
    error: &CubeError,
) -> Result<bool> {
    let budget_exhausted = matches!(error, CubeError::CommandTimedOut { .. });
    if !gate.enabled || !gate.granted_full_budget || !budget_exhausted {
        return Ok(false);
    }
    let Some(backoff) = store.record_workspace_probe_timeout(
        repo,
        workspace_id,
        now_epoch_s,
        gate.initial_secs,
        config::MAX_PROBE_BACKOFF_SECS,
    )?
    else {
        return Ok(false);
    };
    audit!(
        database_path,
        "workspace.probe_backoff_recorded",
        repo = repo,
        workspace_id = workspace_id,
        backoff_until_epoch_s = backoff.backoff_until_epoch_s,
        timeout_count = backoff.timeout_count,
    );
    Ok(true)
}
