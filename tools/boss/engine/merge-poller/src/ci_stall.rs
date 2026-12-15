//! Fleet-wide "CI is not moving" detector (design section 13).
//!
//! Observes the merge poller's full-probe check snapshots across open PRs and
//! raises a live `ci_stalled` operational condition (behind the runtime flag
//! `ci_stall_detection`, default off) when:
//!
//! 1. At least [`CI_STALL_MIN_WAITING_PRS`] (3) distinct open PRs have required
//!    CI checks pending, excluding checks that wait for a person (e.g. per-org
//!    `CheckRole::Review` checks such as LinkedIn's `Owner Approval`) and
//!    non-CI bookkeeping checks (`CheckRole::MergeQueue`), and
//! 2. No CI check or job on any of those waiting PRs has changed state for at
//!    least [`CI_STALL_THRESHOLD`] (30 minutes), after automatic retries.
//!
//! Any CI check or job state transition on a tracked waiting PR (including a
//! check progressing from `QUEUED` to `IN_PROGRESS`, a new job URL appearing,
//! a check completing, a waiting PR merging, or an automatic infra retry being
//! issued) resets the stall clock and clears any active stall condition.
//!
//! Nothing is asked, blocked, or rerouted by this module; it only observes and
//! publishes the live condition state and pass-trace transitions.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiCheck, CiCompleteness};
use boss_protocol::CiFailureClassification;

use crate::TRUNK_QUEUE_CHECK_NAME_PREFIX;
use crate::classify::{owner_from_pr_url, review_signal_checks_for_owner};
use crate::probe::{OpenPrCiStatus, PrLifecycleProbe, PrLifecycleState};

/// Minimum number of distinct open PRs with non-person-gated required CI checks
/// pending before the detector reports a fleet-wide CI stall.
pub const CI_STALL_MIN_WAITING_PRS: usize = 3;

/// Time with no CI check or job state change across the waiting PRs before the
/// detector raises a live stall condition (design section 13: "Reviewer is
/// asked at").
pub const CI_STALL_THRESHOLD: Duration = Duration::from_secs(30 * 60);

/// Time from stall start before urgent escalation is allowed (design section 13).
pub const CI_STALL_ESCALATION_ALLOWED_AFTER: Duration = Duration::from_secs(45 * 60);

/// Time from stall start before the engine alone may deliver an urgent
/// escalation (design section 13).
pub const CI_STALL_ENGINE_ALONE_AFTER: Duration = Duration::from_secs(90 * 60);

/// Named configuration values for the CI-not-moving detector, kept in one place
/// so the initial values from design section 13 can be tuned together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiStallConfig {
    pub min_waiting_prs: usize,
    pub stall_threshold: Duration,
    pub escalation_allowed_after: Duration,
    pub engine_alone_escalation_after: Duration,
}

impl Default for CiStallConfig {
    fn default() -> Self {
        Self {
            min_waiting_prs: CI_STALL_MIN_WAITING_PRS,
            stall_threshold: CI_STALL_THRESHOLD,
            escalation_allowed_after: CI_STALL_ESCALATION_ALLOWED_AFTER,
            engine_alone_escalation_after: CI_STALL_ENGINE_ALONE_AFTER,
        }
    }
}

/// Live fleet condition reported when CI is not moving across open PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiStallState {
    /// Number of distinct open PRs currently waiting on non-person-gated
    /// required CI checks.
    pub waiting_prs: usize,
    /// Unix epoch seconds since which at least `min_waiting_prs` PRs have been
    /// waiting with no CI check or job state change.
    pub since_epoch_s: i64,
    /// Unix epoch seconds of the most recent detection pass confirming the stall.
    pub last_seen_epoch_s: i64,
    /// Sorted PR URLs currently waiting on non-person-gated required CI checks.
    pub waiting_pr_urls: Vec<String>,
    /// Count of currently waiting PRs that already had automatic infrastructure
    /// retries recorded on their current head before stalling.
    pub auto_retried_prs: usize,
}

impl CiStallState {
    /// Key describing material changes (ignoring periodic `last_seen_epoch_s`
    /// refreshes) so health broadcasters push immediately on open, clear, or
    /// waiting-PR changes without re-broadcasting every unchanged pass.
    pub fn material_key(&self) -> (usize, i64, &[String], usize) {
        (
            self.waiting_prs,
            self.since_epoch_s,
            self.waiting_pr_urls.as_slice(),
            self.auto_retried_prs,
        )
    }
}

/// The poller's channel to the live engine conditions registry: `Some` while
/// CI is stalled across open PRs.
pub type CiStallSignal = tokio::sync::watch::Sender<Option<CiStallState>>;

/// A [`CiStallSignal`] that reports no stall until the detector raises one.
pub fn ci_stall_signal() -> Arc<CiStallSignal> {
    Arc::new(tokio::sync::watch::channel(None).0)
}

/// Transition recorded in [`crate::PassTrace`] when a detection pass opens or
/// clears the CI-not-moving condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiStallTransition {
    Opened {
        waiting_prs: usize,
        since_epoch_s: i64,
    },
    Cleared {
        waiting_prs: usize,
        since_epoch_s: i64,
        cleared_at_epoch_s: i64,
    },
}

/// Outcome of evaluating one detection pass against [`CiStallDetector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiStallStep {
    pub active: Option<CiStallState>,
    pub transition: Option<CiStallTransition>,
    pub waiting_prs: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, bon::Builder)]
#[builder(on(String, into))]
struct CheckSnapshot {
    name: String,
    verdict: VerdictKey,
    status: Option<String>,
    conclusion: Option<String>,
    details_url: Option<String>,
    required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum VerdictKey {
    Pass,
    InFlight,
    Fail(String),
}

impl From<&LeafVerdict> for VerdictKey {
    fn from(verdict: &LeafVerdict) -> Self {
        match verdict {
            LeafVerdict::Pass => Self::Pass,
            LeafVerdict::InFlight => Self::InFlight,
            LeafVerdict::Fail { conclusion } => Self::Fail(conclusion.clone()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RetrySnapshot {
    check_name: String,
    job_id: String,
    decision: String,
    retry_job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrCheckFingerprint {
    head_sha: Option<String>,
    /// True when the rollup was empty and legacy combined-status reported pending.
    legacy_pending: bool,
    checks: Vec<CheckSnapshot>,
    retries: Vec<RetrySnapshot>,
}

#[derive(Debug, Clone)]
struct TrackedWaitingPr {
    fingerprint: PrCheckFingerprint,
    unchanged_since_epoch_s: i64,
}

/// Stateful detector carried across merge-poller detection passes.
#[derive(Debug, Default)]
pub struct CiStallDetector {
    config: CiStallConfig,
    /// Previously-observed waiting PRs and when each entered its current check/job state.
    tracked_waiting: BTreeMap<String, TrackedWaitingPr>,
    /// Latest pass timestamp at which any tracked waiting PR moved.
    last_movement_epoch_s: Option<i64>,
    /// Currently active stall condition, if raised.
    active: Option<CiStallState>,
}

impl CiStallDetector {
    pub fn with_config(config: CiStallConfig) -> Self {
        Self {
            config,
            tracked_waiting: BTreeMap::new(),
            last_movement_epoch_s: None,
            active: None,
        }
    }

    pub fn config(&self) -> CiStallConfig {
        self.config
    }

    pub fn active(&self) -> Option<&CiStallState> {
        self.active.as_ref()
    }

    /// Clear any active stall and forget tracked per-PR history (used when
    /// `ci_stall_detection` is toggled off at runtime).
    pub fn disable(&mut self, now_epoch_s: i64) -> CiStallStep {
        self.tracked_waiting.clear();
        self.last_movement_epoch_s = None;
        let transition = self.active.take().map(|prior| CiStallTransition::Cleared {
            waiting_prs: 0,
            since_epoch_s: prior.since_epoch_s,
            cleared_at_epoch_s: now_epoch_s,
        });
        CiStallStep {
            active: None,
            transition,
            waiting_prs: 0,
        }
    }

    /// Observe one completed detection pass's probe snapshot and active
    /// automatic infrastructure-retry records.
    pub fn observe(
        &mut self,
        probe_results: &HashMap<String, Result<PrLifecycleProbe, String>>,
        active_retries: &[CiFailureClassification],
        now_epoch_s: i64,
    ) -> CiStallStep {
        let retries_by_pr = index_active_retries(active_retries);

        // Extract current-pass observations for every successfully probed PR.
        struct CurrentPr {
            waiting: bool,
            retry_pending: bool,
            has_auto_retry: bool,
            latest_retry_epoch_s: Option<i64>,
            fingerprint: PrCheckFingerprint,
        }

        let mut open_prs: BTreeMap<String, CurrentPr> = BTreeMap::new();
        let mut merged_urls: std::collections::HashSet<&str> = std::collections::HashSet::new();

        for (url, result) in probe_results {
            let Ok(probe) = result else {
                continue;
            };
            match &probe.state {
                PrLifecycleState::Merged => {
                    merged_urls.insert(url.as_str());
                }
                PrLifecycleState::ClosedUnmerged => {}
                PrLifecycleState::Open(open) => {
                    let retry_info = retries_for_pr(&retries_by_pr, url, probe.head_ref_oid.as_deref());
                    let (waiting, fingerprint) = extract_pr_check_state(url, probe, &open.ci, retry_info.snapshots);
                    open_prs.insert(
                        url.clone(),
                        CurrentPr {
                            waiting,
                            retry_pending: retry_info.retry_pending,
                            has_auto_retry: retry_info.has_auto_retry,
                            latest_retry_epoch_s: retry_info.latest_retry_epoch_s,
                            fingerprint,
                        },
                    );
                }
            }
        }

        // Step 1: Detect whether ANY check or job moved on any previously
        // tracked waiting PR (including completing all checks, progressing
        // status, changing job URL, merging, or issuing an automatic retry).
        let mut any_movement = false;
        for (url, prev) in &self.tracked_waiting {
            if merged_urls.contains(url.as_str()) {
                any_movement = true;
                break;
            }
            if let Some(curr) = open_prs.get(url)
                && (curr.retry_pending || curr.fingerprint != prev.fingerprint)
            {
                any_movement = true;
                break;
            }
        }
        // An automatic retry currently being triggered (`pending_retry`) on a
        // waiting PR also means automatic retries are still in progress.
        if !any_movement && open_prs.values().any(|curr| curr.waiting && curr.retry_pending) {
            any_movement = true;
        }

        if any_movement {
            self.last_movement_epoch_s = Some(now_epoch_s);
        }

        // Step 2: Rebuild the tracked waiting PR set. New PRs joining the
        // queue start their own `unchanged_since_epoch_s = now_epoch_s`
        // without resetting existing waiting PRs, so new PRs opening during a
        // CI outage cannot suppress the stall detector.
        let mut next_waiting: BTreeMap<String, TrackedWaitingPr> = BTreeMap::new();
        let mut auto_retried_prs = 0usize;
        for (url, curr) in open_prs {
            if !curr.waiting || curr.retry_pending {
                continue;
            }
            if curr.has_auto_retry {
                auto_retried_prs += 1;
            }
            let retry_floor = curr
                .latest_retry_epoch_s
                .map(|ts| ts.min(now_epoch_s))
                .unwrap_or(i64::MIN);
            let unchanged_since_epoch_s = if any_movement {
                now_epoch_s
            } else if let Some(prev) = self.tracked_waiting.get(&url)
                && prev.fingerprint == curr.fingerprint
            {
                prev.unchanged_since_epoch_s.max(retry_floor)
            } else {
                now_epoch_s
            };
            next_waiting.insert(
                url,
                TrackedWaitingPr {
                    fingerprint: curr.fingerprint,
                    unchanged_since_epoch_s,
                },
            );
        }
        self.tracked_waiting = next_waiting;

        let waiting_prs = self.tracked_waiting.len();
        let min_waiting = self.config.min_waiting_prs.max(1);
        let threshold_secs = i64::try_from(self.config.stall_threshold.as_secs()).unwrap_or(i64::MAX);

        // Step 3: Evaluate floor + threshold.
        // Sorting `unchanged_since_epoch_s` ascending gives the timestamp since
        // which at least `min_waiting` PRs have simultaneously been unchanged.
        let next_active = if any_movement || waiting_prs < min_waiting {
            None
        } else {
            let mut since_times: Vec<i64> = self
                .tracked_waiting
                .values()
                .map(|entry| entry.unchanged_since_epoch_s)
                .collect();
            since_times.sort_unstable();
            let floor_since = since_times[min_waiting - 1];
            let quiet_since = match self.last_movement_epoch_s {
                Some(moved_at) => floor_since.max(moved_at),
                None => floor_since,
            };
            let quiet_secs = now_epoch_s.saturating_sub(quiet_since);
            if quiet_secs >= threshold_secs {
                let since_epoch_s = self
                    .active
                    .as_ref()
                    .map(|prior| prior.since_epoch_s.min(quiet_since))
                    .unwrap_or(quiet_since);
                Some(CiStallState {
                    waiting_prs,
                    since_epoch_s,
                    last_seen_epoch_s: now_epoch_s.max(since_epoch_s),
                    waiting_pr_urls: self.tracked_waiting.keys().cloned().collect(),
                    auto_retried_prs,
                })
            } else {
                None
            }
        };

        let transition = match (&self.active, &next_active) {
            (None, Some(opened)) => Some(CiStallTransition::Opened {
                waiting_prs: opened.waiting_prs,
                since_epoch_s: opened.since_epoch_s,
            }),
            (Some(prior), None) => Some(CiStallTransition::Cleared {
                waiting_prs,
                since_epoch_s: prior.since_epoch_s,
                cleared_at_epoch_s: now_epoch_s,
            }),
            _ => None,
        };
        self.active = next_active.clone();

        CiStallStep {
            active: next_active,
            transition,
            waiting_prs,
        }
    }
}

struct PrRetryInfo {
    snapshots: Vec<RetrySnapshot>,
    retry_pending: bool,
    has_auto_retry: bool,
    latest_retry_epoch_s: Option<i64>,
}

fn index_active_retries<'a>(
    active_retries: &'a [CiFailureClassification],
) -> HashMap<&'a str, Vec<&'a CiFailureClassification>> {
    let mut map: HashMap<&'a str, Vec<&'a CiFailureClassification>> = HashMap::new();
    for row in active_retries {
        if row.is_auto_retry() {
            map.entry(row.pr_url.as_str()).or_default().push(row);
        }
    }
    map
}

fn retries_for_pr(
    by_pr: &HashMap<&str, Vec<&CiFailureClassification>>,
    pr_url: &str,
    head_sha: Option<&str>,
) -> PrRetryInfo {
    let Some(rows) = by_pr.get(pr_url) else {
        return PrRetryInfo {
            snapshots: Vec::new(),
            retry_pending: false,
            has_auto_retry: false,
            latest_retry_epoch_s: None,
        };
    };
    let mut snapshots = Vec::new();
    let mut retry_pending = false;
    let mut has_auto_retry = false;
    let mut latest_retry_epoch_s: Option<i64> = None;
    for row in rows {
        if let Some(sha) = head_sha
            && !row.head_sha.is_empty()
            && row.head_sha != sha
        {
            continue;
        }
        if row.decision == "pending_retry" {
            retry_pending = true;
        } else {
            has_auto_retry = true;
        }
        if let Some(ts) = parse_classification_epoch_s(&row.created_at) {
            latest_retry_epoch_s = Some(latest_retry_epoch_s.map_or(ts, |prev| prev.max(ts)));
        }
        snapshots.push(RetrySnapshot {
            check_name: row.check_name.clone(),
            job_id: row.job_id.clone(),
            decision: row.decision.clone(),
            retry_job_id: row.retry_job_id.clone(),
        });
    }
    snapshots.sort();
    PrRetryInfo {
        snapshots,
        retry_pending,
        has_auto_retry,
        latest_retry_epoch_s,
    }
}

fn parse_classification_epoch_s(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<i64>()
        .ok()
        .or_else(|| boss_engine_utils::iso8601::parse_iso8601_lenient(trimmed))
}

/// Whether `name` is a person-gated review check for `owner` (such as
/// LinkedIn's `Owner Approval` / LI-ACL) or a Trunk merge-queue bookkeeping
/// check.
fn is_excluded_check_name(name: &str, review_signal_names: &[&str]) -> bool {
    name.starts_with(TRUNK_QUEUE_CHECK_NAME_PREFIX)
        || review_signal_names
            .iter()
            .any(|review| review.eq_ignore_ascii_case(name))
}

fn is_ci_role_check(check: &CiCheck, review_signal_names: &[&str]) -> bool {
    check.role == CheckRole::Ci && !is_excluded_check_name(&check.name, review_signal_names)
}

/// Extract whether `probe` is waiting on non-person-gated required CI checks,
/// plus its deterministic check/job fingerprint for movement detection.
fn extract_pr_check_state(
    pr_url: &str,
    probe: &PrLifecycleProbe,
    ci_status: &OpenPrCiStatus,
    retries: Vec<RetrySnapshot>,
) -> (bool, PrCheckFingerprint) {
    let owner = owner_from_pr_url(pr_url).unwrap_or("");
    let review_signal_names = review_signal_checks_for_owner(owner);

    if let Some(ci_checks) = &probe.ci_checks {
        let mut checks: Vec<CheckSnapshot> = ci_checks
            .checks
            .iter()
            .filter(|check| is_ci_role_check(check, review_signal_names))
            .map(|check| {
                CheckSnapshot::builder()
                    .name(check.name.clone())
                    .verdict(VerdictKey::from(&check.verdict))
                    .maybe_status(check.status.as_deref().map(str::to_ascii_uppercase))
                    .maybe_conclusion(check.conclusion.as_deref().map(str::to_ascii_uppercase))
                    .maybe_details_url(check.details_url.clone())
                    .required(check.required)
                    .build()
            })
            .collect();
        checks.sort();
        let has_pending_required = checks
            .iter()
            .any(|check| check.required && check.verdict == VerdictKey::InFlight);
        let legacy_pending = checks.is_empty()
            && ci_checks.completeness == CiCompleteness::Missing
            && *ci_status == OpenPrCiStatus::InFlight;
        let waiting = has_pending_required || legacy_pending;
        return (
            waiting,
            PrCheckFingerprint {
                head_sha: probe.head_ref_oid.clone(),
                legacy_pending,
                checks,
                retries,
            },
        );
    }

    // Fallback for synthetic probes that populated `pr_checks` or
    // `outstanding_required_checks` without `ci_checks`.
    if !probe.pr_checks.is_empty() {
        let mut checks: Vec<CheckSnapshot> = probe
            .pr_checks
            .iter()
            .filter(|check| !is_excluded_check_name(&check.name, review_signal_names))
            .map(|check| {
                let verdict = match check.state.as_str() {
                    "passed" => VerdictKey::Pass,
                    "failed" => VerdictKey::Fail(check.conclusion.clone().unwrap_or_else(|| "FAILURE".to_owned())),
                    _ => VerdictKey::InFlight,
                };
                CheckSnapshot::builder()
                    .name(check.name.clone())
                    .verdict(verdict)
                    .status(check.status_label.to_ascii_uppercase())
                    .maybe_conclusion(check.conclusion.as_deref().map(str::to_ascii_uppercase))
                    .maybe_details_url(check.target_url.clone())
                    .required(check.is_required)
                    .build()
            })
            .collect();
        checks.sort();
        let waiting = checks
            .iter()
            .any(|check| check.required && check.verdict == VerdictKey::InFlight);
        return (
            waiting,
            PrCheckFingerprint {
                head_sha: probe.head_ref_oid.clone(),
                legacy_pending: false,
                checks,
                retries,
            },
        );
    }

    let outstanding: Vec<CheckSnapshot> = probe
        .outstanding_required_checks
        .iter()
        .filter(|name| !is_excluded_check_name(name, review_signal_names))
        .map(|name| {
            CheckSnapshot::builder()
                .name(name.clone())
                .verdict(VerdictKey::InFlight)
                .required(true)
                .build()
        })
        .collect();
    let (waiting, legacy_pending, mut checks) = if !outstanding.is_empty() {
        (true, false, outstanding)
    } else if *ci_status == OpenPrCiStatus::InFlight && probe.outstanding_required_checks.is_empty() {
        (true, true, Vec::new())
    } else {
        (false, false, Vec::new())
    };
    checks.sort();
    (
        waiting,
        PrCheckFingerprint {
            head_sha: probe.head_ref_oid.clone(),
            legacy_pending,
            checks,
            retries,
        },
    )
}
