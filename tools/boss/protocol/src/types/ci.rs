//! CI budget accounting, CI remediation, and merge-conflict resolution
//! records, plus the conflict-hotspot reporting types.

use serde::{Deserialize, Serialize};

/// Snapshot of a per-PR CI attempt budget — the wire shape behind the
/// `boss engine ci budget show <work-item-id>` verb (design Phase 11
/// #35). `per_pr_override` is the value of `tasks.ci_attempt_budget`
/// when it has been explicitly set on the PR (otherwise `None`).
/// `product_default` is the product's `ci_attempt_budget` (defaults to
/// `3` when the column is unset). `effective` is what the engine
/// actually uses for budget checks (`per_pr_override` when present,
/// else `product_default`, clamped to `0..=10`). `used` is the live
/// `tasks.ci_attempts_used` counter.
///
/// `blocked_reason` carries the parent's current `tasks.blocked_reason`
/// when the task is `status='blocked'`, so the CLI can surface "now
/// exhausted" vs "now in-flight". `None` when the parent is not blocked
/// (e.g. `in_review` / `done`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiBudgetSnapshot {
    pub work_item_id: String,
    pub effective: i64,
    pub product_default: i64,
    pub used: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_pr_override: Option<i64>,

    /// Recent pre-dispatch CI failure classifications recorded for this work item
    /// (freshest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub recent_classifications: Vec<CiFailureClassification>,
}

/// Recorded pre-dispatch classification of one failing CI job (infrastructure
/// vs deterministic/indeterminate), its retry/fallback decision, host metadata,
/// same-host retry flag, and any refunded CI-fix attempt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiFailureClassification {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub check_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `"infra"`, `"deterministic"`, `"flaky"`, or `"indeterminate"`.
    pub verdict: String,
    /// `"pending_retry"`, `"retried"`, `"retried_and_refunded"`,
    /// `"fallback_retry_limit"`, `"fallback_retry_failed"`, or `"dispatch_fix"`.
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_source_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_host: Option<String>,
    /// Assigned Buildkite agent host observed on the retry job, once known.
    /// `None` means the retry job's host has not yet been observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_host: Option<String>,
    #[serde(default)]
    #[builder(default)]
    pub same_host_retry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refunded_attempt_id: Option<String>,
    /// Engine-formatted one-line summary for the CI popover and CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_summary: Option<String>,
    pub created_at: String,
}

/// Signature marker stored in `CiFailureClassification::matched_signature` when
/// the background coordinator (rather than the deterministic signature table)
/// produced the judgement.
pub const BG_COORDINATOR_CI_SIGNATURE: &str = "bg_coordinator";

/// Signature marker stored in `CiFailureClassification::matched_signature` when
/// the repo owner explicitly approved re-running a failed check (including a
/// non-infrastructure test failure) on a specific PR head.
pub const OWNER_APPROVED_CI_RETRY_SIGNATURE: &str = "owner_approved_ci_retry";

/// One recent job run included in a background-coordinator CI judgement prompt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRecentJobRun {
    pub job_id: String,
    pub branch: String,
    pub state: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Bounded recent history of a CI job on `main` and on other PRs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiJobHistorySummary {
    #[serde(default)]
    #[builder(default)]
    pub on_main: Vec<CiRecentJobRun>,
    #[serde(default)]
    #[builder(default)]
    pub on_other_prs: Vec<CiRecentJobRun>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Bounded summary of a pull request's changed files and line counts for CI judgement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiPrDiffSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_ref_name: Option<String>,
    pub additions: u64,
    pub changed_files_count: u64,
    pub deletions: u64,
    #[serde(default)]
    #[builder(default)]
    pub files: Vec<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Payload (`ci_ambiguous_classification`) stored in `gatekeeper_events.original_payload_json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiAmbiguousClassificationRequest {
    pub job_id: String,
    pub check_name: String,
    pub deterministic_summary: String,
    pub deterministic_verdict: String,
    pub head_sha: String,
    pub job_state: String,
    pub pr_diff_summary: CiPrDiffSummary,
    pub pr_url: String,
    pub provider_url: String,
    pub recent_job_history: CiJobHistorySummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_reason: Option<String>,
}

/// Unclear failing job snapshot included in [`CiFairTestJudgementRequest`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiUnclearJobSummary {
    pub job_id: String,
    pub check_name: String,
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Payload (`ci_fair_test_judgement`) stored in `gatekeeper_events.original_payload_json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiFairTestJudgementRequest {
    pub attempt_id: String,
    pub attempt_trigger_head_sha: String,
    pub head_sha: String,
    pub pr_diff_summary: CiPrDiffSummary,
    pub pr_url: String,
    #[serde(default)]
    #[builder(default)]
    pub prior_failed_checks: Vec<String>,
    pub recent_job_history: CiJobHistorySummary,
    #[serde(default)]
    #[builder(default)]
    pub unclear_jobs: Vec<CiUnclearJobSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_task_id: Option<String>,
}

/// Prior CI-fix attempt summary included in [`CiExhaustedBudgetRequest`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiPriorAttemptSummary {
    pub attempt_id: String,
    pub head_sha_at_trigger: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_class: Option<String>,
}

/// Failing check snapshot included in [`CiExhaustedBudgetRequest`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiCurrentFailureSummary {
    pub check_name: String,
    pub conclusion: String,
    pub target_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,
}

/// Payload (`ci_exhausted_budget`) stored in `gatekeeper_events.original_payload_json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiExhaustedBudgetRequest {
    pub attempts_used: i64,
    #[serde(default)]
    #[builder(default)]
    pub current_failures: Vec<CiCurrentFailureSummary>,
    pub effective_budget: i64,
    pub head_sha: String,
    pub pr_diff_summary: CiPrDiffSummary,
    pub pr_url: String,
    #[serde(default)]
    #[builder(default)]
    pub prior_attempts: Vec<CiPriorAttemptSummary>,
    pub recent_job_history: CiJobHistorySummary,
}

impl CiFailureClassification {
    /// Whether this decision represents an automatic infrastructure retry that
    /// avoided spending a CI-fix attempt.
    pub fn is_auto_retry(&self) -> bool {
        matches!(
            self.decision.as_str(),
            "pending_retry" | "retried" | "retried_and_refunded"
        )
    }

    /// Whether this record came from a background-coordinator CI judgement.
    pub fn is_coordinator_judgement(&self) -> bool {
        self.matched_signature.as_deref() == Some(BG_COORDINATOR_CI_SIGNATURE)
    }

    /// Whether this record came from an explicit owner-approved CI re-run.
    pub fn is_owner_approved_retry(&self) -> bool {
        self.matched_signature.as_deref() == Some(OWNER_APPROVED_CI_RETRY_SIGNATURE)
    }

    /// Canonical one-line human description of this classification decision.
    pub fn summary_line(&self) -> String {
        if let Some(ref s) = self.display_summary
            && !s.is_empty()
        {
            return s.clone();
        }
        self.format_summary()
    }

    /// Compute the canonical one-line human description from the structured fields.
    pub fn format_summary(&self) -> String {
        let retry_host_note = self
            .retry_host
            .as_deref()
            .or(self.host.as_deref())
            .filter(|h| !h.is_empty())
            .map(|h| format!(" ({h})"))
            .unwrap_or_default();
        if self.is_owner_approved_retry() {
            let reason = self
                .signal_label
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(self.verdict.as_str());
            return match self.decision.as_str() {
                "pending_retry" => format!("Owner approved CI re-run ({reason}); retry requested"),
                "retried" => {
                    if self.same_host_retry {
                        format!("Owner approved CI re-run ({reason}); retried on same host{retry_host_note}")
                    } else {
                        format!("Owner approved CI re-run ({reason}); retried")
                    }
                }
                _ => format!("Owner approved CI re-run ({reason})"),
            };
        }
        if self.is_coordinator_judgement() {
            let reason = self
                .signal_label
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(self.verdict.as_str());
            return match self.decision.as_str() {
                "pending_retry" => {
                    if self.same_host_retry {
                        format!(
                            "Background coordinator judged this infrastructure: {reason}; retry requested on same host{retry_host_note}"
                        )
                    } else {
                        format!("Background coordinator judged this infrastructure: {reason}; retry requested")
                    }
                }
                "retried" => {
                    if self.same_host_retry {
                        format!(
                            "Background coordinator judged this infrastructure: {reason}; retried on same host{retry_host_note}"
                        )
                    } else {
                        format!("Background coordinator judged this infrastructure: {reason}; retried")
                    }
                }
                "retried_and_refunded" => {
                    if self.same_host_retry {
                        format!(
                            "Background coordinator judged this infrastructure: {reason}; retried on same host{retry_host_note}, prior attempt refunded"
                        )
                    } else {
                        format!(
                            "Background coordinator judged this infrastructure: {reason}; retried, prior attempt refunded"
                        )
                    }
                }
                "fallback_retry_failed" => format!(
                    "Background coordinator judged this infrastructure: {reason}; retry API call failed, falling back to CI repair"
                ),
                "attempt_refunded" => {
                    format!("Background coordinator refunded prior CI-fix attempt: {reason}")
                }
                "attempt_not_refunded" => {
                    format!("Background coordinator kept prior CI-fix attempt charged: {reason}")
                }
                "extra_attempt_granted" => {
                    if let Some(focus) = self.log_excerpt.as_deref().filter(|s| !s.is_empty()) {
                        format!("Background coordinator granted one extra repair attempt (focus: {focus}): {reason}")
                    } else {
                        format!("Background coordinator granted one extra repair attempt: {reason}")
                    }
                }
                "extra_attempt_declined" => format!(
                    "Background coordinator declined an extra repair attempt: {reason}; automatic repair exhausted"
                ),
                _ => {
                    if matches!(self.verdict.as_str(), "code" | "deterministic" | "flaky") {
                        format!("Background coordinator judged this a code failure: {reason}; dispatching CI repair")
                    } else {
                        format!("Background coordinator judged this unclear: {reason}; dispatching CI repair")
                    }
                }
            };
        }
        let host_part = self
            .host
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(|h| format!(" on {h}"))
            .unwrap_or_default();
        let label = self
            .signal_label
            .as_deref()
            .or(self.matched_signature.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.verdict.as_str());
        match self.decision.as_str() {
            "pending_retry" => {
                if self.same_host_retry {
                    format!(
                        "Infrastructure failure{host_part} ({label}): retry requested on same host{retry_host_note}, no attempt used"
                    )
                } else {
                    format!("Infrastructure failure{host_part} ({label}): retry requested, no attempt used")
                }
            }
            "retried" => {
                if self.same_host_retry {
                    format!(
                        "Infrastructure failure{host_part} ({label}): retried on same host{retry_host_note}, no attempt used"
                    )
                } else {
                    format!("Infrastructure failure{host_part} ({label}): retried, no attempt used")
                }
            }
            "retried_and_refunded" => {
                if self.same_host_retry {
                    format!(
                        "Infrastructure failure{host_part} ({label}): retried on same host{retry_host_note}, prior attempt refunded"
                    )
                } else {
                    format!("Infrastructure failure{host_part} ({label}): retried, prior attempt refunded")
                }
            }
            "fallback_retry_limit" => {
                if self.same_host_retry {
                    if self.verdict == "infra" {
                        format!(
                            "Infrastructure failure{host_part} ({label}): retry landed on same host; falling back to CI repair"
                        )
                    } else {
                        format!("Retry on same host{host_part} failed ({label}); falling back to CI repair")
                    }
                } else if self.verdict == "infra" {
                    format!(
                        "Infrastructure failure{host_part} ({label}): retry limit reached; falling back to CI repair"
                    )
                } else {
                    format!("Retry{host_part} failed ({label}); falling back to CI repair")
                }
            }
            "fallback_retry_failed" => {
                format!("Infrastructure failure{host_part} ({label}): retry API call failed; falling back to CI repair")
            }
            _ => format!("Failure{host_part} ({label}): dispatching CI repair"),
        }
    }
}

/// Payload for [`crate::FrontendRequest::GrantCiFixAttempt`]: grant one extra
/// CI-fix attempt after automatic repair is exhausted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrantCiFixAttempt {
    pub work_item_id: String,
}

/// One engine attempt to clear a CI failure on an `in_review` PR —
/// the wire shape of a `ci_remediations` row. Sibling of
/// [`ConflictResolution`]; the side-table-not-tasks-row rationale is
/// the same (`merge-conflict-handling-in-review.md` §Q3). Stored as
/// a sibling to `WorkExecution` rather than as a `Task` because the
/// attempt is not itself a kanban work item; it's an engine-managed
/// remediation tied to its parent via `work_item_id`.
///
/// `status` values: `pending` (row created, worker not yet
/// dispatched), `running` (worker holds a lease and is editing),
/// `succeeded` (push landed, CI green again), `superseded` (a newer
/// attempt — or a human push — replaced this one), `failed` (worker
/// gave up / errored), `abandoned` (engine declined to spawn, e.g.
/// budget exhausted or product opt-out).
///
/// `attempt_kind` distinguishes `'fix'` (the worker reads logs and
/// pushes a code change) from `'retrigger'` (the engine just re-runs
/// the failing job — cheap, doesn't consume budget). Re-triggers are
/// chosen pre-spawn for unambiguous infra signals (`STARTUP_FAILURE`);
/// the worker may also pivot from `'fix'` to a re-trigger if its
/// triage classifies the failure as `'flaky_or_infra'`.
///
/// `consumes_budget` is the engine's post-hoc answer to "did this
/// count against `tasks.ci_attempts_used`?" — `1` for a fix attempt
/// that actually pushed, `0` for re-triggers and triage-bailouts.
/// `triage_class` is the worker's classification of the failure
/// after reading the log (`'tractable'` / `'flaky_or_infra'` /
/// `'unfixable'`); `None` until the worker fills it.
///
/// `failed_checks` is a JSON-encoded list of `{name, conclusion,
/// provider, target_url, provider_job_id}` snapshots captured at
/// trigger time; `log_excerpt` is the failing-job log tail the
/// engine fetched pre-spawn and seeded into the worker prompt
/// (typically the last 200 lines).
///
/// `pr_url` / `pr_number` / `head_branch` are snapshots of the
/// parent's PR state at trigger time so the row stays interpretable
/// after the parent's branch is recycled. `head_sha_at_trigger` is
/// the discriminator that the UNIQUE key
/// (`(work_item_id, head_sha_at_trigger, attempt_kind)`) uses to
/// keep two probes on the same failure from creating two rows. For a
/// merge-queue rebounce this is the PR head attributed to the dequeue event;
/// `before_commit_sha` separately stores the synthetic merged-result commit.
/// `head_sha_after` brackets the worker's push (`None` on failure
/// or for re-trigger-only attempts); on an attempt abandoned because a newer
/// head superseded it, it instead records that superseding head (which may be
/// a human push or rebase).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CiRemediation {
    pub id: String,
    pub product_id: String,
    pub work_item_id: String,
    pub attempt_kind: String,
    pub consumes_budget: i64,
    pub created_at: String,
    /// JSON-encoded list of failing-check snapshots, one entry per
    /// failed required check at trigger time. Wire-encoded as a
    /// string so the engine can roll the schema forward without
    /// bumping this type; consumers parse on demand.
    pub failed_checks: String,

    pub head_branch: String,
    pub head_sha_at_trigger: String,
    pub pr_number: i64,
    pub pr_url: String,
    pub status: String,
    /// For `failure_kind='merge_queue_rebounce'`: the `beforeCommit.oid`
    /// from the `RemovedFromMergeQueueEvent` — the synthetic merge SHA
    /// that failed CI. Workers must fetch CI logs from this SHA, not from
    /// the PR head (whose checks are green). `None` for `'pr_branch_ci'`
    /// attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_commit_sha: Option<String>,
    /// Historical base of the failed queue construction, even if checks were not captured.
    #[serde(default)]
    pub queue_base_sha: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cube_lease_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cube_workspace_id: Option<String>,

    /// Discriminates the origin of this attempt:
    /// `'pr_branch_ci'` — the PR's own required checks failed on the PR's
    /// head SHA (the normal path). `'merge_queue_rebounce'` — the PR was
    /// dequeued from GitHub's merge queue with `reason=FAILED_CHECKS` on a
    /// synthetic merge commit; the PR's own CI is green.
    /// `None` on rows written before this field existed (treated as
    /// `'pr_branch_ci'`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,

    /// JSON snapshot of failing jobs and Bazel targets, read by
    /// `review_fix_evidence_v1`. No new snapshots are collected: new rows hold
    /// `{"ok":false,"reason":"not_gathered_on_path"}` unless a granted attempt
    /// copies an earlier value. `None` on rows written before the column
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_detail: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha_after: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,

    /// Soft FK to the `tasks.id` of the `kind=revision` task this attempt
    /// spawned, or `None` until the producer creates the revision. Set when
    /// the CI-failure producer calls the revision-create path for `fix` kind
    /// attempts (Phase 2+ of `unify-pr-remediation-on-revisions.md`);
    /// `None` for all pre-unification rows and for `retrigger` attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_task_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_class: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
}

/// One engine attempt to clear a merge conflict on an `in_review`
/// PR — the wire shape of a `conflict_resolutions` row. Stored as a
/// sibling to `WorkExecution` rather than as a `Task` because the
/// attempt is not itself a kanban work item; it's an engine-managed
/// remediation tied to its parent via `work_item_id`. See
/// `tools/boss/docs/designs/merge-conflict-handling-in-review.md`
/// (Q3) for the side-table-not-tasks-row rationale.
///
/// `status` values: `pending` (row created, worker not yet
/// dispatched), `running` (worker holds a lease and is editing),
/// `succeeded` (push landed, PR back to mergeable), `superseded`
/// (a newer attempt — or a human push — replaced this one),
/// `failed` (worker gave up / errored), `abandoned` (engine
/// declined to spawn, e.g. churn-threshold or product opt-out),
/// `deferred` (the conflict is recorded but its resolution waits until a
/// merge is requested for the PR or a human asks; no attempt has been
/// made). A `deferred` row ends as `superseded`, with
/// `deferral_end_reason` saying what ended it.
///
/// `pr_url` / `pr_number` / `head_branch` / `base_branch` are
/// snapshots of the parent's PR state at trigger time so the row
/// stays interpretable after the parent's branch is recycled.
/// `base_sha_at_trigger` is the conflict-event discriminator that
/// the UNIQUE key (`(work_item_id, base_sha_at_trigger)`) uses to
/// keep two probes on the same conflict from creating two rows.
/// `head_sha_before` / `head_sha_after` bracket the worker's push.
/// `conflict_diagnosis` is structured JSON produced by the
/// pre-spawn diagnosis collector — null until the engine fills it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ConflictResolution {
    pub id: String,
    pub product_id: String,
    pub work_item_id: String,
    pub base_branch: String,
    pub created_at: String,
    pub head_branch: String,
    pub pr_number: i64,
    pub pr_url: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha_at_trigger: Option<String>,

    /// Structured JSON output of the pre-spawn diagnosis collector.
    /// Wire-encoded as a string so the engine can roll the schema
    /// forward without bumping this type; consumers parse on demand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_diagnosis: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cube_lease_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cube_workspace_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha_after: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha_before: Option<String>,

    /// Soft FK to the `tasks.id` of the `kind=revision` task this attempt
    /// spawned, or `None` until the producer creates the revision. Set when
    /// the merge-conflict producer calls the revision-create path
    /// (Phase 2+ of `unify-pr-remediation-on-revisions.md`); `None` for
    /// all pre-unification rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_task_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,

    /// Which detection path produced this row: `"review_watch"` (the
    /// original `conflict_watch` in-review detection) or
    /// `"producer_rebase"` (a normal worker's own `cube workspace
    /// rebase` hitting `REBASED_WITH_CONFLICTS` mid-task, previously
    /// invisible to telemetry). Defaults to `"review_watch"` so
    /// pre-existing rows are attributed correctly.
    #[serde(default = "default_review_watch_event_source")]
    #[builder(default = default_review_watch_event_source())]
    pub event_source: String,

    /// Per-event classification derived from the conflicted file
    /// paths (`boss_conflict_diagnosis::classify_conflict_class`):
    /// `lockfile` / `build_file` / `registry` / `migration` / `test` /
    /// `semantic` / `mixed` / `unknown`. `None` for rows written
    /// before this column existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_class: Option<String>,

    /// Which escalation-ladder rung resolved this conflict (0-3). The
    /// ladder (rungs 0-2) doesn't exist yet — until it ships, every
    /// resolution goes through today's only path, the full worker
    /// (rung 3). `None` for non-terminal or pre-migration rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by_rung: Option<i64>,

    /// Which mechanical rung (0 = deterministic resolvers, 1 =
    /// engine-direct rebase) is *currently* being driven inline by the
    /// engine's conflict ladder for this attempt, or `None` when no
    /// mechanical rung is in flight. Unlike [`Self::resolved_by_rung`]
    /// (a terminal telemetry stamp of the rung that *succeeded*), this is
    /// a live-execution marker: the mechanical rungs run in-process with
    /// no dispatched worker and no `revision_task_id`, so if the engine
    /// restarts mid-rung the attempt would otherwise vanish with no
    /// verdict. A non-`None` value on startup means the attempt was
    /// killed mid-rung and must be recovered
    /// ([`crate`]-side `reconcile_orphaned_conflict_ladder_attempts`).
    /// Set when a rung begins and cleared the moment it concludes (retire,
    /// halt, or fall-through). `None` for every non-mechanical row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanical_rung_in_flight: Option<i64>,

    /// `true` once the repo owner has answered the architectural-mismatch
    /// question for this attempt (rewrite or force a merge). From then on
    /// `architectural_mismatch` is no longer an allowed exit: the engine
    /// refuses `mark-failed` with that reason and the worker prompt does not
    /// offer it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub mismatch_exit_barred: bool,

    /// Which arm of the just-in-time resolution rollout this row was
    /// assigned at detection: `"deferred"` (resolution waits for a merge
    /// request) or `"control"` (resolved on detection). `None` for rows
    /// written while deferral was off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferral_arm: Option<String>,

    /// Set on a row that recorded a deferred conflict once the deferral is
    /// over: `merge_requested`, `human_request`, `deferral_disabled` or
    /// `resolution_started` when the conflict was handed to the resolver,
    /// `conflict_cleared` when the PR stopped conflicting on its own, and
    /// `pr_merged` / `pr_closed` when the PR ended first. `None` on every
    /// row that is not an ended deferral.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferral_end_reason: Option<String>,

    /// Ordered tier decisions, including retries. Stored as a JSON TEXT
    /// column and decoded by the work-db mapper. `conflicts list --json`
    /// emits this as an array of objects, not a nested JSON string.
    /// Absent on historical attempts whose routing was only logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ladder_outcomes: Option<Vec<LadderDecision>>,

    /// Latest mechanical outcome or fall-through reason, preserved when an
    /// agent is scheduled. For direct worker routing, the scheduling reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ladder_reason: Option<String>,
}

/// One completed conflict-ladder tier decision. `recorded_at` is the
/// engine clock string written at persist time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LadderDecision {
    pub outcome: String,
    pub reason: String,
    pub recorded_at: String,
    pub tier: String,
}

fn default_review_watch_event_source() -> String {
    "review_watch".to_owned()
}

/// Aggregated hotspot report over `conflict_resolutions.conflict_diagnosis`
/// for one product (Layer 0 telemetry — see `tools/boss/docs/designs/
/// merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`).
/// Exposed as `boss engine conflicts hotspots`. Always scoped to a single
/// `product_id` — hotspot data is only meaningful within one repo, so the
/// query never blends products.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictHotspotReport {
    pub product_id: String,
    /// Number of successful fetched-base diagnoses included for this product.
    /// Historical diagnoses without a fetched base tip, and probes that
    /// recorded an error, are excluded.
    pub total_events: u64,
    /// Per-file conflict frequency, most-frequent first, capped to the
    /// requested top-N.
    pub file_frequency: Vec<ConflictFileFrequency>,
    /// Per-file-pair co-conflict frequency (how often two files
    /// conflicted in the same event), most-frequent first, capped to
    /// the requested top-N. `path_a` < `path_b` lexicographically so
    /// each pair appears once.
    pub file_pair_frequency: Vec<ConflictFilePairFrequency>,
    /// Per-class counts (lockfile / build_file / registry / migration /
    /// test / semantic / mixed / unknown), most-frequent first.
    pub class_counts: Vec<ConflictClassCount>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictFileFrequency {
    pub path: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictFilePairFrequency {
    pub path_a: String,
    pub path_b: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictClassCount {
    pub class: String,
    pub count: u64,
}
/// Worker-reported verification of the tree rebased onto current origin/main.
/// Each failed queue job must be covered by successful Bazel invocations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct QueueCiEvidence {
    pub main_sha: String,
    pub verified_head_sha: String,
    pub queue_sha: String,
    pub queue_base_sha: String,
    pub runs: Vec<QueueCiRun>,
    /// GitHub enqueuePullRequest receipt, required for an unchanged-head delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_entry_id: Option<String>,
    /// RFC 3339 `mergeQueueEntry.enqueuedAt` from the same receipt. Anchors
    /// the dedup boundary: queue failures at or before it are superseded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_entry_enqueued_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct QueueCiRun {
    pub check_name: String,
    /// The captured failing check's target_url (including job fragment, if present).
    pub source_url: String,
    /// Complete Bazel command, including every failed target, or the whole job.
    pub command: String,
    pub exit_code: i32,
    pub output: String,
    /// Explains target coverage; whole-job failures must reproduce the full invocation.
    pub coverage: String,
}

/// Normalized overall CI state for a work item's bound PR as last observed by
/// the engine's merge poller.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskCiOverallState {
    Pending,
    Passing,
    Failing,
    Unknown,
}

impl TaskCiOverallState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passing => "passing",
            Self::Failing => "failing",
            Self::Unknown => "unknown",
        }
    }
}

/// One per-check entry inside [`TaskCiState`], decoded from the engine's
/// stored PR-head check observation without triggering any new GitHub calls.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskCiCheck {
    pub name: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
}

/// Engine's current view of a work item's PR CI state, derived from stored
/// merge-poller observation columns without making new GitHub calls.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskCiState {
    pub state: TaskCiOverallState,
    #[serde(default)]
    #[builder(default)]
    pub checks: Vec<TaskCiCheck>,
    #[serde(default)]
    pub head_sha: Option<String>,
    /// RFC 3339 UTC timestamp of the CI observation, or `None` when not yet
    /// observed.
    #[serde(default)]
    pub observed_at: Option<String>,
}

impl ConflictResolution {
    /// Compact projection shared by lifecycle pushes and Activity lists.
    pub fn list_entry(&self) -> super::EngineAttemptListEntry {
        let mut extra = std::collections::BTreeMap::new();
        if let Some(id) = &self.revision_task_id {
            extra.insert("revision_task_id".into(), id.clone());
        }
        if let Some(arm) = &self.deferral_arm {
            extra.insert("deferral_arm".into(), arm.clone());
        }
        if let Some(reason) = &self.deferral_end_reason {
            extra.insert("deferral_end_reason".into(), reason.clone());
        }
        super::EngineAttemptListEntry {
            id: self.id.clone(),
            product_id: self.product_id.clone(),
            kind: "conflict".into(),
            work_item_id: Some(self.work_item_id.clone()),
            pr_url: self.pr_url.clone(),
            status: self.status.clone(),
            failure_reason: self.failure_reason.clone(),
            created_at: self.created_at.clone(),
            started_at: self.started_at.clone(),
            finished_at: self.finished_at.clone(),
            extra,
        }
    }
}

impl CiRemediation {
    /// Compact projection shared by lifecycle pushes and Activity lists.
    pub fn list_entry(&self) -> super::EngineAttemptListEntry {
        let mut extra = std::collections::BTreeMap::new();
        if let Some(id) = &self.revision_task_id {
            extra.insert("revision_task_id".into(), id.clone());
        }
        extra.insert("attempt_kind".into(), self.attempt_kind.clone());
        super::EngineAttemptListEntry {
            id: self.id.clone(),
            product_id: self.product_id.clone(),
            kind: "ci".into(),
            work_item_id: Some(self.work_item_id.clone()),
            pr_url: self.pr_url.clone(),
            status: self.status.clone(),
            failure_reason: self.failure_reason.clone(),
            created_at: self.created_at.clone(),
            started_at: self.started_at.clone(),
            finished_at: self.finished_at.clone(),
            extra,
        }
    }
}

/// One failing target parsed from a CI job log excerpt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiJobTargetDetail {
    pub label: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Infrastructure-vs-change classification attached to a CI job log read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CiJobFailureClassification {
    /// `"infra"`, `"deterministic"`, `"flaky"`, or `"indeterminate"`.
    pub verdict: String,
    /// `"stored"` when loaded from `ci_failure_classifications`, or `"live"` when
    /// evaluated directly against the provider build record and log.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_label: Option<String>,
}

/// Bounded failing-job log excerpt plus metadata returned by `ReadCiJobLog`
/// (`bossctl ci log`, `boss ci log`). Includes job identity, host, classification, parsed
/// failing targets, and a tail of the cleaned provider log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CiJobLogExcerpt {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub available_jobs: Vec<String>,
    pub classification: CiJobFailureClassification,
    pub conclusion: String,
    pub job_name: String,
    pub pr_url: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub targets: Vec<CiJobTargetDetail>,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

impl CiJobLogExcerpt {
    /// The human-readable rendering shared by `bossctl ci log` and `boss ci log`.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("PR: {}\n", self.pr_url));
        if let Some(sha) = self.head_sha.as_deref() {
            out.push_str(&format!("Head: {sha}\n"));
        }
        out.push_str(&format!(
            "Job: {} ({}, {})\n",
            self.job_name, self.conclusion, self.provider
        ));
        if let Some(job_id) = self.job_id.as_deref() {
            out.push_str(&format!("Job ID: {job_id}\n"));
        }
        if let Some(build_id) = self.build_id.as_deref() {
            out.push_str(&format!("Build: {build_id}\n"));
        }
        out.push_str(&format!("URL: {}\n", self.url));
        if self.agent.is_some() || self.os.is_some() {
            out.push_str(&format!(
                "Host: {} (OS: {})\n",
                self.agent.as_deref().unwrap_or("unknown"),
                self.os.as_deref().unwrap_or("unknown")
            ));
        }
        let cls = &self.classification;
        let sig = cls
            .signal_label
            .as_deref()
            .or(cls.matched_signature.as_deref())
            .unwrap_or("none");
        out.push_str(&format!(
            "Classification: {} ({sig}, source={})\n",
            cls.verdict, cls.source
        ));
        if let Some(ev) = cls.evidence.as_deref() {
            out.push_str(&format!("Evidence: {ev}\n"));
        }
        if !self.targets.is_empty() {
            out.push_str("\nFailed targets:\n");
            for target in &self.targets {
                out.push_str(&format!("- {} [{}]\n", target.label, target.status));
                if let Some(error) = target.error.as_deref() {
                    for line in error.lines() {
                        out.push_str(&format!("    {line}\n"));
                    }
                }
            }
        }
        if let Some(tail) = self.log_tail.as_deref() {
            out.push_str("\nLog excerpt:\n");
            out.push_str(tail);
            if !tail.ends_with('\n') {
                out.push('\n');
            }
        }
        if self.available_jobs.len() > 1 {
            out.push_str(&format!("\nOther failing jobs: {}\n", self.available_jobs.join(", ")));
        }
        out.trim_end().to_owned()
    }
}

/// What a `RetryCiJob` receipt re-ran: one failing job, or a whole build
/// whose jobs produced no failing command (infrastructure recovery).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiRetryTarget {
    #[default]
    Job,
    Build,
}

/// Receipt returned by `RetryCiJob` (`bossctl ci retry`) after triggering a
/// provider job retry. Background coordinator calls are confined to
/// infrastructure-classified failures, rate-limited per PR/job, and audited
/// in the gatekeeper digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CiJobRetryReceipt {
    pub classification_verdict: String,
    pub evidence: String,
    pub job_id: String,
    pub job_name: String,
    pub pr_url: String,
    pub provider_output: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gatekeeper_action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_label: Option<String>,
    /// Whether the receipt describes a whole-build retry rather than a
    /// single job retry. The engine decides from the resolved CI target, so
    /// clients do not compare signature strings.
    #[serde(default)]
    #[builder(default)]
    pub retry_target: CiRetryTarget,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_classification(
        decision: &str,
        same_host_retry: bool,
        retry_host: Option<&str>,
    ) -> CiFailureClassification {
        CiFailureClassification::builder()
            .id("cfc_1")
            .work_item_id("task_1")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .head_sha("sha-1")
            .check_name("buildkite/mono/bazel-build-test")
            .job_id("job-1")
            .host("rascal")
            .verdict("infra")
            .decision(decision)
            .matched_signature("disk_full")
            .signal_label("disk full")
            .maybe_retry_host(retry_host.map(str::to_owned))
            .same_host_retry(same_host_retry)
            .created_at("1700000000")
            .build()
    }

    #[test]
    fn format_summary_renders_same_host_for_auto_retry_decisions() {
        assert_eq!(
            sample_classification("pending_retry", false, None).format_summary(),
            "Infrastructure failure on rascal (disk full): retry requested, no attempt used"
        );
        assert_eq!(
            sample_classification("pending_retry", true, Some("rascal")).format_summary(),
            "Infrastructure failure on rascal (disk full): retry requested on same host (rascal), no attempt used"
        );
        assert_eq!(
            sample_classification("retried", false, Some("empiricist")).format_summary(),
            "Infrastructure failure on rascal (disk full): retried, no attempt used"
        );
        assert_eq!(
            sample_classification("retried", true, Some("rascal")).format_summary(),
            "Infrastructure failure on rascal (disk full): retried on same host (rascal), no attempt used"
        );
        assert_eq!(
            sample_classification("retried_and_refunded", false, Some("empiricist")).format_summary(),
            "Infrastructure failure on rascal (disk full): retried, prior attempt refunded"
        );
        assert_eq!(
            sample_classification("retried_and_refunded", true, Some("rascal")).format_summary(),
            "Infrastructure failure on rascal (disk full): retried on same host (rascal), prior attempt refunded"
        );
        assert_eq!(
            sample_classification("fallback_retry_limit", true, None).format_summary(),
            "Infrastructure failure on rascal (disk full): retry landed on same host; falling back to CI repair"
        );
        assert_eq!(
            sample_classification("fallback_retry_failed", false, None).format_summary(),
            "Infrastructure failure on rascal (disk full): retry API call failed; falling back to CI repair"
        );
    }

    #[test]
    fn format_summary_renders_background_coordinator_judgements_with_reason() {
        let infra = CiFailureClassification::builder()
            .id("cfc_bg_1")
            .work_item_id("task_1")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .head_sha("sha-1")
            .check_name("buildkite/mono/bazel-build-test")
            .job_id("job-1")
            .host("rascal")
            .verdict("infra")
            .decision("retried")
            .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
            .signal_label("network reset fetching crates")
            .created_at("1700000000")
            .build();
        assert_eq!(
            infra.format_summary(),
            "Background coordinator judged this infrastructure: network reset fetching crates; retried"
        );

        let mut flaky = infra.clone();
        flaky.verdict = "flaky".into();
        flaky.decision = "dispatch".into();
        flaky.signal_label = Some("test passed in recent history".into());
        assert_eq!(
            flaky.format_summary(),
            "Background coordinator judged this a code failure: test passed in recent history; dispatching CI repair"
        );

        let refund = CiFailureClassification::builder()
            .id("cfc_bg_2")
            .work_item_id("task_1")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .head_sha("sha-2")
            .check_name("buildkite/mono/bazel-build-test")
            .job_id("fair-test:cir_1")
            .verdict("unclear")
            .decision("attempt_refunded")
            .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
            .signal_label("runner OOM killed test shard before assertions ran")
            .refunded_attempt_id("cir_1")
            .created_at("1700000000")
            .build();
        assert_eq!(
            refund.format_summary(),
            "Background coordinator refunded prior CI-fix attempt: runner OOM killed test shard before assertions ran"
        );

        let extra = CiFailureClassification::builder()
            .id("cfc_bg_3")
            .work_item_id("task_1")
            .pr_url("https://github.com/spinyfin/mono/pull/1")
            .head_sha("sha-3")
            .check_name("buildkite/mono/bazel-build-test")
            .job_id("budget-exhausted:sha-3")
            .verdict("code")
            .decision("extra_attempt_granted")
            .matched_signature(BG_COORDINATOR_CI_SIGNATURE)
            .signal_label("prior attempts edited macOS path while Linux hit E2BIG")
            .log_excerpt("Linux-only: argv over 128 KiB in permissions_tests.rs:1274; pass the policy path instead of inlining it")
            .created_at("1700000000")
            .build();
        assert_eq!(
            extra.format_summary(),
            "Background coordinator granted one extra repair attempt (focus: Linux-only: argv over 128 KiB in permissions_tests.rs:1274; pass the policy path instead of inlining it): prior attempts edited macOS path while Linux hit E2BIG"
        );
    }
}
