//! `FrontendRequest::GetPrStatus` / `GetPrBody` / `GetPrChecks` handlers —
//! `boss pr status` / `boss pr body` / `boss pr checks`, the bounded
//! read-only PR-state verbs over state Boss already stores, so a worker
//! does not need `gh pr view` / `gh pr list --head` / `gh pr checks` just
//! to answer "what's my own PR's mergeable/CI/body state."
//!
//! Attribution is identical to [`super::context`] / [`super::proposals`]:
//! reused via [`attribute_caller`], never re-implemented, so the three
//! verbs cannot drift on what "attribution failed" means.
//!
//! `GetPrStatus` is read-only against the merge poller's already-stored
//! snapshot by default; `refresh: true` allows exactly one bounded,
//! rate-limited on-demand probe per call — see [`PrStatusRefreshBudget`].
//! `GetPrBody` never talks to GitHub at all: it returns the execution-start
//! snapshot [`WorkDb::get_execution_pr_body_before`] already captured.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"Read-only model access and the exposure boundary".

use super::context::own_task;
use super::proposals::{attribute_caller, send_rejection};
use super::*;

use std::time::Duration;

use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiChecks, CiCompleteness, CiObservation, CiReading};
use boss_observation_contracts::{OpenPrCiStatus, PrLifecycleState};
use boss_protocol::{
    PrBodyView, PrCheckView, PrChecksOutcome, PrChecksView, PrStatusView, ProposalErrorCode, ProposalSubmissionError,
    WAIT_MAX_DURATION_SECS,
};

/// `work_invalidated` reason published when a `boss pr status --refresh`
/// observation changed a stored PR-state column. `pub(super)` so the handler
/// tests assert on the same constant the handler publishes.
pub const PR_STATUS_REFRESHED_REASON: &str = "pr_status_refreshed";

/// Engine-wide bound on `boss pr status --refresh` probes: at most
/// [`Self::MAX_PER_WINDOW`] live `gh pr view` calls per
/// [`Self::WINDOW_SECS`]-second **fixed** window, shared across every
/// worker in the pool, PLUS a [`Self::PER_EXECUTION_COOLDOWN_SECS`] minimum
/// spacing between two refreshes from the same execution. This is what
/// stops a refresh flag from becoming a second polling loop layered on top
/// of the merge poller's own: the per-execution cooldown stops any single
/// worker from burning the whole engine-wide budget by looping `--refresh`
/// itself, and the window cap bounds the fleet even if every worker plays
/// nicely. When either limit is hit, [`handle_get_pr_status`] returns the
/// stored snapshot with `refresh_throttled: true` rather than blocking or
/// erroring — see that function's doc comment.
#[derive(Default)]
pub struct PrStatusRefreshBudget {
    window: StdMutex<RefreshWindow>,
}

#[derive(Default)]
struct RefreshWindow {
    window_start_secs: i64,
    count_in_window: u32,
    /// Last refresh timestamp per execution id, for the per-execution
    /// cooldown. Entries are never pruned: each is a few bytes and the
    /// number of executions an engine ever sees is bounded, so a background
    /// sweep isn't worth the complexity.
    last_refresh_by_execution: HashMap<String, i64>,
}

impl PrStatusRefreshBudget {
    /// Bucket width for the engine-wide cap. This is a **fixed** (tumbling)
    /// window, not a sliding one: `now_secs` is bucketed into
    /// `WINDOW_SECS`-second buckets and the counter resets at each bucket
    /// boundary, so a burst straddling a boundary can in principle land up
    /// to `2 * MAX_PER_WINDOW` probes within a short span. That looseness is
    /// accepted for a soft, best-effort cap — the per-execution cooldown is
    /// what actually bounds any single caller's contribution to a burst.
    const WINDOW_SECS: i64 = 60;
    /// `pub(super)`: exercised directly by `app::tests::pr_status`'s budget
    /// exhaustion test, so the test can burn exactly the real limit instead
    /// of a magic number that would silently drift from the real one.
    pub const MAX_PER_WINDOW: u32 = 20;
    /// Minimum spacing, in seconds, between two `--refresh` probes issued by
    /// the SAME execution. `pub(super)` for the same reason as
    /// `MAX_PER_WINDOW`.
    pub(super) const PER_EXECUTION_COOLDOWN_SECS: i64 = 10;

    /// Try to claim one refresh slot for `execution_id` at `now_secs` (Unix
    /// epoch seconds). Checks the per-execution cooldown first (cheap, and
    /// it must not itself consume a window slot), then the engine-wide
    /// window. `false` means the caller must fall back to the stored
    /// snapshot.
    fn try_acquire(&self, execution_id: &str, now_secs: i64) -> bool {
        let mut window = self.window.lock().expect("pr status refresh budget mutex poisoned");
        if let Some(&last) = window.last_refresh_by_execution.get(execution_id)
            && now_secs - last < Self::PER_EXECUTION_COOLDOWN_SECS
        {
            return false;
        }
        if now_secs - window.window_start_secs >= Self::WINDOW_SECS {
            window.window_start_secs = now_secs;
            window.count_in_window = 0;
        }
        if window.count_in_window < Self::MAX_PER_WINDOW {
            window.count_in_window += 1;
            window
                .last_refresh_by_execution
                .insert(execution_id.to_owned(), now_secs);
            true
        } else {
            false
        }
    }
}

/// Engine-wide bound on Kanban CI-icon click refreshes (`RecheckPrChecks`).
/// A per-PR cooldown plus a fixed window cap stop a click path from becoming
/// a second polling loop; when either limit is hit the handler returns the
/// stored card patch instead of probing GitHub again.
struct RecheckPrChecksBudget {
    window: StdMutex<RecheckWindow>,
}

#[derive(Default)]
struct RecheckWindow {
    window_start_secs: i64,
    count_in_window: u32,
    last_refresh_by_pr: HashMap<String, i64>,
}

impl RecheckPrChecksBudget {
    const WINDOW_SECS: i64 = 60;
    const MAX_PER_WINDOW: u32 = 20;
    const PER_PR_COOLDOWN_SECS: i64 = 5;

    fn global() -> &'static Self {
        static BUDGET: std::sync::OnceLock<RecheckPrChecksBudget> = std::sync::OnceLock::new();
        BUDGET.get_or_init(|| Self {
            window: StdMutex::new(RecheckWindow::default()),
        })
    }

    fn try_acquire(&self, pr_url: &str, now_secs: i64) -> bool {
        let mut window = self.window.lock().expect("recheck pr checks budget mutex poisoned");
        if let Some(&last) = window.last_refresh_by_pr.get(pr_url)
            && now_secs - last < Self::PER_PR_COOLDOWN_SECS
        {
            return false;
        }
        if now_secs - window.window_start_secs >= Self::WINDOW_SECS {
            window.window_start_secs = now_secs;
            window.count_in_window = 0;
        }
        if window.count_in_window < Self::MAX_PER_WINDOW {
            window.count_in_window += 1;
            window.last_refresh_by_pr.insert(pr_url.to_owned(), now_secs);
            true
        } else {
            false
        }
    }
}

/// The effective bound PR for the calling execution, and the task id whose
/// `tasks` row carries the merge-poller-written PR-state columns
/// (`pr_mergeable_state`, `pr_merge_state_status`, `pr_head_sha`,
/// `pr_status_observed_at`) for it.
///
/// For an ordinary task/chore, the task's own bound `pr_url` answers both
/// questions. A `revision_implementation` execution's task never owns a PR
/// by design — `task.pr_url` is always NULL for `kind = 'revision'` — so
/// the bound PR, and the row the merge poller actually polls, belong to the
/// chain root instead. Mirrors the fallback chain already used by
/// `completion::execution_started` / `completion::metadata_gate`:
/// `task_bound_pr_url` -> `execution.pr_url` -> chain-root `pr_url`.
/// Without this, every revision worker (the largest population of `boss pr
/// status`/`boss pr body` callers) reads/writes a row that never has PR
/// state on it.
struct EffectivePr {
    status_task_id: String,
    pr_url: Option<String>,
}

fn resolve_effective_pr(work_db: &WorkDb, task: &Task, execution: &boss_work_db::WorkExecution) -> EffectivePr {
    if let Some(url) = boss_execution_runner::task_bound_pr_url(task) {
        return EffectivePr {
            status_task_id: task.id.clone(),
            pr_url: Some(url.to_owned()),
        };
    }
    if execution.kind == ExecutionKind::RevisionImplementation {
        let pr_url = execution
            .pr_url
            .clone()
            .filter(|u| !u.is_empty())
            .or_else(|| work_db.get_revision_chain_root_pr_url(&task.id));
        if pr_url.is_some() {
            let status_task_id = work_db
                .get_revision_chain_root_task_id(&task.id)
                .unwrap_or_else(|| task.id.clone());
            return EffectivePr { status_task_id, pr_url };
        }
    }
    EffectivePr {
        status_task_id: task.id.clone(),
        pr_url: None,
    }
}

/// Whether a PR this run opens should start as a draft. A run with no PR yet
/// also leaves an intent behind, so the engine can adopt the draft even if the
/// publication announcement never reaches it.
fn draft_creation_policy(server_state: &ServerState, work_db: &WorkDb, effective: &EffectivePr) -> bool {
    let manual = server_state.settings.is_enabled("default_pr_draft_mode");
    let create_draft = manual
        || server_state
            .feature_flags
            .is_enabled(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG);
    if create_draft
        && effective.pr_url.is_none()
        && let Err(err) = work_db.record_draft_pr_intent(&effective.status_task_id, manual)
    {
        tracing::warn!(work_item_id = %effective.status_task_id, ?err, "failed to record draft PR intent");
    }
    create_draft
}

/// Record the head Cube says this run published, and take ownership of a draft
/// it says it just opened. `candidate_urls` are the
/// command's PR URLs that passed the product-repository gate. A draft with no
/// recorded intent is left for a person when `default_manual` is set.
pub fn record_draft_creation(
    work_db: &WorkDb,
    execution_id: &str,
    command: &str,
    output: &str,
    candidate_urls: &[String],
    default_manual: bool,
) {
    if !boss_engine_completion::pr_url_capture::is_pr_url_finalization_command_str(command) {
        return;
    }
    let Some(published) = parse_published_announcement(output) else {
        return;
    };
    let Some(url) = published.pr_url.filter(|url| candidate_urls.contains(url)) else {
        return;
    };
    // The head this run delivered to the PR, should its delivery be accepted.
    if let Err(err) = work_db.record_draft_pr_published_head(&url, execution_id, &published.sha) {
        tracing::warn!(execution_id, pr_url = %url, ?err, "failed to record the published PR head");
    }
    if !opened_draft(output) {
        return;
    }
    let record = || -> anyhow::Result<()> {
        let work_item_id = work_db.get_execution(execution_id)?.work_item_id;
        let manual = work_db.draft_pr_intent(&work_item_id)?.unwrap_or(default_manual);
        work_db.record_draft_pr_created(&url, &work_item_id, manual)?;
        work_db.clear_draft_pr_intent(&work_item_id)
    };
    if let Err(err) = record() {
        tracing::warn!(execution_id, pr_url = %url, ?err, "failed to record draft PR creation");
    }
}

fn opened_draft(output: &str) -> bool {
    let json = output
        .find('{')
        .zip(output.rfind('}'))
        .filter(|(start, end)| end > start)
        .and_then(|(start, end)| serde_json::from_str::<serde_json::Value>(&output[start..=end]).ok());
    json.is_some_and(|value| value.get("draft") == Some(&serde_json::Value::Bool(true)))
        || output.lines().any(|line| line.trim() == "draft true")
}

pub(super) async fn handle_get_pr_status(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::GetPrStatus { run_id, refresh } = req else {
        unreachable!()
    };

    let caller = match attribute_caller(&server_state, &work_db, peer_pid, &run_id) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(
                run_id = %run_id,
                peer_pid = ?peer_pid,
                code = %error.code,
                "get_pr_status rejected: attribution failed",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    let task = match own_task(&work_db, &caller.work_item_id) {
        Ok(task) => task,
        Err(err) => {
            tracing::error!(work_item_id = %caller.work_item_id, ?err, "get_pr_status failed to read task");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr status: {err}")),
            );
        }
    };
    let execution = match work_db.get_execution(&caller.execution_id) {
        Ok(execution) => execution,
        Err(err) => {
            tracing::error!(execution_id = %caller.execution_id, ?err, "get_pr_status failed to read execution");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr status: {err}")),
            );
        }
    };
    let effective = resolve_effective_pr(&work_db, &task, &execution);
    let create_draft = draft_creation_policy(&server_state, &work_db, &effective);
    let append_only = execution.kind == ExecutionKind::RevisionImplementation
        && server_state
            .feature_flags
            .is_enabled(boss_feature_flags::APPEND_FIX_COMMITS_FLAG);
    let rebase_requirement = (execution.kind == ExecutionKind::RevisionImplementation)
        .then(|| work_db.revision_rebase_requirement(Some(task.created_via.as_str()), &execution.id))
        .flatten();
    let rebase_required = rebase_requirement.is_some();
    let rebase_required_reason = rebase_requirement.map(|req| req.rewrite_reason());

    let snapshot = match work_db.get_pr_status_snapshot(&effective.status_task_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            tracing::error!(
                work_item_id = %caller.work_item_id,
                status_task_id = %effective.status_task_id,
                "get_pr_status failed: resolved status task has no row",
            );
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, "attributed work item could not be read"),
            );
        }
        Err(err) => {
            tracing::error!(work_item_id = %caller.work_item_id, ?err, "get_pr_status failed to read");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr status: {err}")),
            );
        }
    };
    // The resolved PR URL is authoritative over the status-task row's own
    // `pr_url` column — normally identical, but the effective resolution
    // can know about a bound PR the row hasn't caught up to yet (e.g. right
    // after a revision's `execution.pr_url` was stamped, before the chain
    // root row itself was touched).
    let pr_url_for_display = effective.pr_url.clone().or_else(|| snapshot.pr_url.clone());

    // Nothing to refresh: no PR yet, or the caller didn't ask.
    let Some(pr_url) = effective.pr_url.clone().filter(|_| refresh) else {
        return send_response(
            &sink,
            &request_id,
            FrontendEvent::PrStatusResult {
                status: PrStatusView::builder()
                    .append_only(append_only)
                    .rebase_required(rebase_required)
                    .maybe_rebase_required_reason(rebase_required_reason)
                    .create_draft(create_draft)
                    .maybe_pr_url(pr_url_for_display)
                    .maybe_mergeable(snapshot.mergeable)
                    .maybe_merge_state_status(snapshot.merge_state_status)
                    .maybe_head_sha(snapshot.head_sha)
                    .maybe_observed_at(snapshot.observed_at)
                    .build(),
            },
        );
    };

    let now_secs = boss_engine_utils::epoch_time::now_epoch_secs();
    if !server_state
        .pr_status_refresh_budget
        .try_acquire(&caller.execution_id, now_secs)
    {
        tracing::debug!(
            work_item_id = %caller.work_item_id,
            pr_url = %pr_url,
            "get_pr_status: refresh budget exhausted, returning stored snapshot",
        );
        return send_response(
            &sink,
            &request_id,
            FrontendEvent::PrStatusResult {
                status: PrStatusView::builder()
                    .append_only(append_only)
                    .rebase_required(rebase_required)
                    .maybe_rebase_required_reason(rebase_required_reason)
                    .create_draft(create_draft)
                    .pr_url(pr_url)
                    .maybe_mergeable(snapshot.mergeable)
                    .maybe_merge_state_status(snapshot.merge_state_status)
                    .maybe_head_sha(snapshot.head_sha)
                    .maybe_observed_at(snapshot.observed_at)
                    .refresh_throttled(true)
                    .build(),
            },
        );
    }

    let probe = match server_state.merge_probe.probe(&pr_url).await {
        Ok(probe) => probe,
        Err(err) => {
            tracing::warn!(
                work_item_id = %caller.work_item_id,
                pr_url = %pr_url,
                ?err,
                "get_pr_status: refresh probe failed, returning stored snapshot",
            );
            return send_response(
                &sink,
                &request_id,
                FrontendEvent::PrStatusResult {
                    status: PrStatusView::builder()
                        .append_only(append_only)
                        .rebase_required(rebase_required)
                        .maybe_rebase_required_reason(rebase_required_reason)
                        .create_draft(create_draft)
                        .pr_url(pr_url)
                        .maybe_mergeable(snapshot.mergeable)
                        .maybe_merge_state_status(snapshot.merge_state_status)
                        .maybe_head_sha(snapshot.head_sha)
                        .maybe_observed_at(snapshot.observed_at)
                        .build(),
                },
            );
        }
    };

    // Only a genuinely `Open` probe carries mergeability worth persisting —
    // mirrors `merge_poller::sweep::update_pr_poll_state`'s own `Open`
    // guard. A merged/closed/404 probe must not clobber the stored
    // `pr_mergeable_state`/`pr_merge_state_status`/`pr_head_sha` with
    // "unknown"/NULL: the merge poller (which keeps probing terminal PRs
    // long enough to finalize them) is responsible for reconciling that
    // transition, not this bounded refresh path.
    let PrLifecycleState::Open(open) = &probe.state else {
        tracing::debug!(
            work_item_id = %caller.work_item_id,
            pr_url = %pr_url,
            "get_pr_status: refresh probe observed a non-open PR; returning stored snapshot without persisting",
        );
        return send_response(
            &sink,
            &request_id,
            FrontendEvent::PrStatusResult {
                status: PrStatusView::builder()
                    .append_only(append_only)
                    .rebase_required(rebase_required)
                    .maybe_rebase_required_reason(rebase_required_reason)
                    .create_draft(create_draft)
                    .pr_url(pr_url)
                    .maybe_mergeable(snapshot.mergeable)
                    .maybe_merge_state_status(snapshot.merge_state_status)
                    .maybe_head_sha(snapshot.head_sha)
                    .maybe_observed_at(snapshot.observed_at)
                    .build(),
            },
        );
    };

    let mergeable = boss_engine_merge_poller::mergeable_state_str(open.mergeability);
    let probe_merge_state_status =
        (!probe.raw_merge_state_status.is_empty()).then_some(probe.raw_merge_state_status.as_str());
    let probe_head_sha = probe.head_ref_oid.as_deref();
    use boss_work_db::now_string;
    let observed_at = now_string();
    match work_db.set_pr_status_observation(
        &effective.status_task_id,
        mergeable,
        probe_merge_state_status,
        probe_head_sha,
        &observed_at,
    ) {
        Ok(true) => {
            // The observation moved a column the Review-column classifier
            // (`classify_review_section`) or the merge poller's changed-guard
            // reads. The poller's next sweep will diff its probe against the
            // row just written and find nothing new to announce, so this is
            // the only place the invalidation can come from. Without it the
            // app keeps the section it was last sent (typically Pending, with
            // mergeability still "unknown") until some unrelated invalidation
            // on the product topic triggers a tree refetch, while the engine
            // classifies the card Ready. Published through the poller's own
            // publisher: a read-oriented refresh must not run the
            // frontend-mutation reconcile or kick the scheduler.
            server_state
                .publisher
                .publish_work_item_changed(&task.product_id, &effective.status_task_id, PR_STATUS_REFRESHED_REASON)
                .await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %caller.work_item_id,
                pr_url = %pr_url,
                ?err,
                "get_pr_status: failed to persist refresh observation (response still reflects the live probe)",
            );
        }
    }

    // Mirror the write path's COALESCE: a probe response missing a field
    // must not report it as null to the caller when a known-good stored
    // value exists — otherwise a `--refresh` caller sees a blanked field
    // that a later plain `boss pr status` (reading the coalesced row back)
    // would not.
    let merge_state_status = probe_merge_state_status.or(snapshot.merge_state_status.as_deref());
    let head_sha = probe_head_sha.or(snapshot.head_sha.as_deref());

    send_response(
        &sink,
        &request_id,
        FrontendEvent::PrStatusResult {
            status: PrStatusView::builder()
                .append_only(append_only)
                .rebase_required(rebase_required)
                .maybe_rebase_required_reason(rebase_required_reason)
                .create_draft(create_draft)
                .pr_url(pr_url)
                .mergeable(mergeable)
                .maybe_merge_state_status(merge_state_status)
                .maybe_head_sha(head_sha)
                .observed_at(observed_at)
                .refreshed(true)
                .build(),
        },
    );
}

pub(super) async fn handle_get_pr_body(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::GetPrBody { run_id } = req else {
        unreachable!()
    };

    let caller = match attribute_caller(&server_state, &work_db, peer_pid, &run_id) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(
                run_id = %run_id,
                peer_pid = ?peer_pid,
                code = %error.code,
                "get_pr_body rejected: attribution failed",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    let task = match own_task(&work_db, &caller.work_item_id) {
        Ok(task) => task,
        Err(err) => {
            tracing::error!(work_item_id = %caller.work_item_id, ?err, "get_pr_body failed to read task");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr body: {err}")),
            );
        }
    };
    let execution = match work_db.get_execution(&caller.execution_id) {
        Ok(execution) => execution,
        Err(err) => {
            tracing::error!(execution_id = %caller.execution_id, ?err, "get_pr_body failed to read execution");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr body: {err}")),
            );
        }
    };
    let effective = resolve_effective_pr(&work_db, &task, &execution);

    let title = match work_db.get_execution_pr_title_before(&caller.execution_id) {
        Ok(title) => title,
        Err(err) => {
            tracing::error!(
                execution_id = %caller.execution_id,
                ?err,
                "get_pr_body failed to read execution title snapshot",
            );
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr body: {err}")),
            );
        }
    };

    let body = match work_db.get_execution_pr_body_before(&caller.execution_id) {
        Ok(body) => body,
        Err(err) => {
            tracing::error!(
                execution_id = %caller.execution_id,
                ?err,
                "get_pr_body failed to read execution snapshot",
            );
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr body: {err}")),
            );
        }
    };

    send_response(
        &sink,
        &request_id,
        FrontendEvent::PrBodyResult {
            body: PrBodyView::builder()
                .maybe_pr_url(effective.pr_url)
                .maybe_title(title)
                .maybe_body(body)
                .build(),
        },
    );
}

/// A publication's verified GitHub head SHA, and the PR it belongs to when
/// the command named one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedAnnouncement {
    pub sha: String,
    pub pr_url: Option<String>,
}

/// Parse a `cube pr create|update|ensure|push` publication for the verified
/// GitHub head SHA. Accepts the JSON payload (`--json`) and the default
/// two-line output (`<pr-url>\nhead <sha>`).
#[cfg(any(test, feature = "test-support"))]
pub fn parse_published_head(output: &str) -> Option<String> {
    parse_published_announcement(output).map(|published| published.sha)
}

pub fn parse_published_announcement(output: &str) -> Option<PublishedAnnouncement> {
    fn as_sha(value: &str) -> Option<String> {
        let sha = value.trim();
        (6..=64)
            .contains(&sha.len())
            .then_some(sha)
            .filter(|sha| sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned)
    }
    fn from_value(value: &serde_json::Value) -> Option<PublishedAnnouncement> {
        let sha = value
            .get("head")
            .and_then(|head| head.as_str())
            .and_then(as_sha)
            .or_else(|| value.get("github_head").and_then(|head| head.as_str()).and_then(as_sha))?;
        let pr_url = value
            .get("url")
            .and_then(|url| url.as_str())
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(|url| {
                boss_engine_completion::pr_url_capture::extract_pr_url_from_text(url).unwrap_or_else(|| url.to_owned())
            });
        Some(PublishedAnnouncement { sha, pr_url })
    }

    let trimmed = output.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return from_value(&value);
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && end > start
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&trimmed[start..=end])
        && let Some(published) = from_value(&value)
    {
        return Some(published);
    }

    // Deployed `cube pr create|update` prints `{url}\nhead {sha}` (then an
    // optional confirmation line). Grok's combined stdout+stderr and
    // follow-up bodies that cite an origin PR put extra URLs in the same
    // observation; the SHA still belongs to the URL on the preceding line,
    // not to every URL in the text.
    let mut sha = None;
    let mut url_before_head = None;
    let mut last_url = None;
    for line in trimmed.lines() {
        let line = line.trim();
        if let Some(url) = boss_engine_completion::pr_url_capture::extract_pr_url_from_text(line) {
            last_url = Some(url);
        }
        let rest = line
            .strip_prefix("head ")
            .or_else(|| line.strip_prefix("head: "))
            .map(str::trim);
        if let Some(rest) = rest
            && let Some(parsed) = as_sha(rest)
        {
            sha = Some(parsed);
            url_before_head = last_url.clone();
        }
    }
    let sha = sha?;
    let urls = boss_engine_completion::pr_url_capture::extract_all_pr_urls_from_text(output);
    let pr_url = url_before_head.or_else(|| (urls.len() == 1).then(|| urls[0].clone()));
    Some(PublishedAnnouncement { sha, pr_url })
}

/// Whether a `cube pr` command reported a head without pushing anything, so
/// its time is not when that head was published.
pub fn publication_pushed_nothing(output: &str) -> bool {
    let trimmed = output.trim();
    let json = trimmed
        .find('{')
        .zip(trimmed.rfind('}'))
        .filter(|(start, end)| end > start)
        .and_then(|(start, end)| serde_json::from_str::<serde_json::Value>(&trimmed[start..=end]).ok());
    let action = json.as_ref().and_then(|value| value.get("action")?.as_str());
    matches!(action, Some("already_exists" | "noop")) || trimmed.lines().any(|line| line.trim() == "nothing pushed")
}

/// Announce a publication's head for the PR it actually published. Ignores
/// read-only `gh pr view|list|edit` output and unverified SHA-shaped text.
/// Returns the announced head.
pub fn announce_from_publication_output(
    observations: &boss_observation_contracts::ci_observations::CiObservations,
    command: &str,
    output: &str,
    candidate_urls: &[String],
) -> Option<String> {
    if !boss_engine_completion::pr_url_capture::is_pr_url_finalization_command_str(command) {
        return None;
    }
    let published = parse_published_announcement(output)?;
    let url = if let Some(url) = published.pr_url.as_deref() {
        candidate_urls.iter().find(|candidate| candidate.as_str() == url)
    } else if candidate_urls.len() == 1 {
        candidate_urls.first()
    } else {
        None
    };
    let url = url?;
    observations.announce_head(url, &published.sha);
    Some(published.sha)
}

/// A push can move the PR head without printing a head that can be read, so
/// what this run published earlier no longer stands.
/// [`record_draft_creation`] records it again from output that names one.
/// Mentions of a push inside a search or commit message, and a Cube
/// invocation that reported it pushed nothing, leave the published head.
pub fn forget_superseded_publication(work_db: &WorkDb, execution_id: &str, command: &str, output: &str) {
    if is_superseding_push_command(command)
        && !publication_pushed_nothing(output)
        && let Err(err) = work_db.forget_draft_pr_published_heads(execution_id)
    {
        tracing::warn!(execution_id, ?err, "failed to forget the superseded PR head");
    }
}

/// A command that actually invokes a push, not text that merely names one.
pub(super) fn is_superseding_push_command(command: &str) -> bool {
    if !boss_engine_completion::pr_url_capture::is_revision_push_command_str(command) {
        return false;
    }
    let normalized = boss_engine_gh_invocation::with_named_binaries_as_bare_names(command);
    boss_engine_gh_invocation::is_git_push(&normalized)
        || cube_pr_push_unquoted(&normalized)
        || cube_pr_push_in_shell_c(&normalized)
}

fn cube_pr_push_unquoted(command: &str) -> bool {
    ["update", "ensure", "push"]
        .iter()
        .any(|verb| unquoted_contains(command, &format!("cube pr {verb}")))
}

/// Whole-command `bash`/`zsh`/`sh -c` wrapper whose quoted payload is a Cube push.
fn cube_pr_push_in_shell_c(command: &str) -> bool {
    let s = command.trim();
    let after_path = s
        .strip_prefix("/usr/bin/")
        .or_else(|| s.strip_prefix("/bin/"))
        .unwrap_or(s);
    let mut rest = None;
    for name in ["zsh", "bash", "sh"] {
        if let Some(tail) = after_path.strip_prefix(name)
            && (tail.is_empty() || tail.starts_with(char::is_whitespace))
        {
            rest = Some(tail.trim_start());
            break;
        }
    }
    let Some(rest) = rest else {
        return false;
    };
    if !rest.starts_with('-') {
        return false;
    }
    let Some((flags, after)) = rest.split_once(char::is_whitespace) else {
        return false;
    };
    if !flags.contains('c') {
        return false;
    }
    let after = after.trim();
    let payload = after
        .strip_prefix('\'')
        .and_then(|inner| inner.strip_suffix('\''))
        .or_else(|| after.strip_prefix('"').and_then(|inner| inner.strip_suffix('"')));
    payload.is_some_and(cube_pr_push_unquoted)
}

fn unquoted_contains(haystack: &str, needle: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = haystack.as_bytes();
    let needle_b = needle.as_bytes();
    let mut i = 0;
    while i + needle_b.len() <= bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && in_double {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && bytes[i..].starts_with(needle_b) {
            return true;
        }
        i += 1;
    }
    false
}

pub fn invalidate_unverified_push(
    observations: &boss_observation_contracts::ci_observations::CiObservations,
    work_db: &WorkDb,
    task: &Task,
    execution: &boss_work_db::WorkExecution,
) {
    if let Some(url) = resolve_effective_pr(work_db, task, execution).pr_url {
        observations.invalidate_head(&url);
    }
}

struct DeclaredWaitGuard {
    registry: Arc<boss_engine_completion::wait_registry::WaitRegistry>,
    server_state: Arc<ServerState>,
    execution_id: String,
    holder_id: u64,
}

impl Drop for DeclaredWaitGuard {
    fn drop(&mut self) {
        self.registry.release(
            &self.execution_id,
            self.holder_id,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            "pr_checks_wait_ended",
        );
        let server_state = self.server_state.clone();
        boss_task_scope::spawn(async move {
            server_state.broadcast_live_worker_states().await;
        });
    }
}

pub(super) async fn handle_get_pr_checks(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::GetPrChecks {
        run_id,
        wait,
        timeout_secs,
        pushed_head,
    } = req
    else {
        unreachable!()
    };

    let caller = match attribute_caller(&server_state, &work_db, peer_pid, &run_id) {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(
                run_id = %run_id,
                peer_pid = ?peer_pid,
                code = %error.code,
                "get_pr_checks rejected: attribution failed",
            );
            return send_rejection(&sink, &request_id, error);
        }
    };

    let task = match own_task(&work_db, &caller.work_item_id) {
        Ok(task) => task,
        Err(err) => {
            tracing::error!(work_item_id = %caller.work_item_id, ?err, "get_pr_checks failed to read task");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr checks: {err}")),
            );
        }
    };
    let execution = match work_db.get_execution(&caller.execution_id) {
        Ok(execution) => execution,
        Err(err) => {
            tracing::error!(execution_id = %caller.execution_id, ?err, "get_pr_checks failed to read execution");
            return send_rejection(
                &sink,
                &request_id,
                ProposalSubmissionError::new(ProposalErrorCode::Internal, format!("failed to read pr checks: {err}")),
            );
        }
    };
    let effective = resolve_effective_pr(&work_db, &task, &execution);
    let Some(pr_url) = effective.pr_url.clone() else {
        return send_response(
            &sink,
            &request_id,
            FrontendEvent::PrChecksResult {
                checks: PrChecksView::builder().outcome(PrChecksOutcome::NoPr).build(),
            },
        );
    };

    let waiting = wait || timeout_secs.is_some();
    let requested_timeout_secs = if waiting {
        timeout_secs
            .unwrap_or(WAIT_MAX_DURATION_SECS)
            .clamp(1, WAIT_MAX_DURATION_SECS)
    } else {
        SNAPSHOT_FETCH_SECS
    };
    let retention = if waiting
        && server_state
            .feature_flags
            .is_enabled(boss_feature_flags::PROMPT_CACHE_CI_WAIT_CAP_FLAG)
    {
        match work_db.get_execution_driver_slug(&caller.execution_id) {
            Ok(slug) => slug.as_deref().and_then(boss_engine_driver::prompt_cache_retention_for),
            Err(err) => {
                tracing::warn!(
                    execution_id = %caller.execution_id,
                    ?err,
                    "get_pr_checks: driver slug unavailable; not capping wait for prompt cache"
                );
                None
            }
        }
    } else {
        None
    };
    let timeout_secs = boss_engine_driver::prompt_cache_ci_wait_secs(requested_timeout_secs, retention);
    let yield_before_retention = waiting && timeout_secs < requested_timeout_secs;

    let mut interest = server_state.ci_observations.subscribe(&pr_url);
    let wait_guard = if waiting {
        match declare_pr_checks_wait(&server_state, &caller.execution_id, &pr_url, timeout_secs) {
            Ok(guard) => Some(guard),
            Err(error) => {
                return send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::PrChecksResult {
                        checks: PrChecksView::builder()
                            .outcome(PrChecksOutcome::Error)
                            .error(error)
                            .pr_url(&pr_url)
                            .build(),
                    },
                );
            }
        }
    } else {
        None
    };

    // Request-scoped: never written back to the shared observations, so a
    // caller on a stale checkout cannot move the head other waiters see.
    let workspace_head = pushed_head.filter(|head| {
        head.len() == 40
            && head.bytes().all(|byte| byte.is_ascii_hexdigit())
            && server_state
                .feature_flags
                .is_enabled(boss_feature_flags::PR_CHECKS_WORKSPACE_HEAD_FLAG)
    });
    let expected_head = || {
        server_state
            .ci_observations
            .announced_head(&pr_url)
            .or_else(|| workspace_head.clone())
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let unknown_head_deadline =
        tokio::time::Instant::now() + Duration::from_secs(3).min(Duration::from_secs(timeout_secs));
    let mut last_view: Option<PrChecksView> = None;
    // When the workspace head was first seen to differ from the observed one.
    let mut mismatch_since: Option<tokio::time::Instant> = None;
    loop {
        // An unannounced workspace head can simply be wrong (the PR moved on
        // without this checkout), and then no observation will ever match it.
        // A fetch started after the allowance that still disagrees settles it.
        if waiting
            && server_state.ci_observations.announced_head(&pr_url).is_none()
            && let Some(expected) = workspace_head.as_deref()
            && let Some((observed, fetched_at)) = interest.observed_head()
            && observed != expected
        {
            let since = *mismatch_since.get_or_insert_with(tokio::time::Instant::now);
            if fetched_at >= since + WORKSPACE_HEAD_ALLOWANCE {
                drop(wait_guard);
                return send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::PrChecksResult {
                        checks: head_mismatch_view(&pr_url, &observed, expected),
                    },
                );
            }
        } else {
            mismatch_since = None;
        }
        let announced = expected_head();
        match announced.as_deref() {
            None => {
                if !waiting || tokio::time::Instant::now() >= unknown_head_deadline {
                    drop(wait_guard);
                    return send_response(
                        &sink,
                        &request_id,
                        FrontendEvent::PrChecksResult {
                            checks: unknown_head_view(&pr_url),
                        },
                    );
                }
            }
            Some(head) => match interest.current(head) {
                CiReading::Observed(observation) => {
                    if observation.head_sha.as_deref().is_some_and(|sha| sha != head) {
                        // Stale publish for a superseded head: keep waiting.
                    } else {
                        let view = view_from_observation(&pr_url, &observation);
                        last_view = Some(view.clone());
                        if matches!(view.outcome, PrChecksOutcome::Pass | PrChecksOutcome::Fail) {
                            let announced_now = expected_head();
                            if announced_now != announced {
                                continue;
                            }
                            drop(wait_guard);
                            return send_response(&sink, &request_id, FrontendEvent::PrChecksResult { checks: view });
                        }
                        if !waiting {
                            drop(wait_guard);
                            return send_response(&sink, &request_id, FrontendEvent::PrChecksResult { checks: view });
                        }
                    }
                }
                CiReading::Stale | CiReading::Pending => {}
            },
        }

        let next_deadline = if announced.is_none() {
            deadline.min(unknown_head_deadline)
        } else {
            deadline
        };
        let remaining = next_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            drop(wait_guard);
            return send_response(
                &sink,
                &request_id,
                FrontendEvent::PrChecksResult {
                    checks: wait_deadline_view(&pr_url, last_view, waiting, yield_before_retention),
                },
            );
        }
        tokio::select! {
            changed = interest.changed() => {
                if changed.is_err() {
                    drop(wait_guard);
                    return send_response(
                        &sink,
                        &request_id,
                        FrontendEvent::PrChecksResult {
                            checks: cancelled_view(&pr_url, last_view),
                        },
                    );
                }
            }
            _ = sink.closed() => {
                drop(wait_guard);
                return send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::PrChecksResult {
                        checks: cancelled_view(&pr_url, last_view),
                    },
                );
            }
            _ = tokio::time::sleep(remaining) => {
                if announced.is_none() { continue; }
                drop(wait_guard);
                return send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::PrChecksResult {
                        checks: wait_deadline_view(&pr_url, last_view, waiting, yield_before_retention),
                    },
                );
            }
        }
    }
}

const SNAPSHOT_FETCH_SECS: u64 = 5;

/// How long GitHub gets to report a just-pushed workspace head before a wait
/// that has no announced head gives up on it. Shorter than the poll interval,
/// so the next fetch decides.
const WORKSPACE_HEAD_ALLOWANCE: Duration = Duration::from_secs(20);

fn head_mismatch_view(pr_url: &str, observed: &str, expected: &str) -> PrChecksView {
    PrChecksView::builder()
        .outcome(PrChecksOutcome::Error)
        .pr_url(pr_url)
        .head_sha(observed)
        .error(format!(
            "PR head {observed} differs from workspace pushed head {expected}; fetch and move the workspace onto the PR's head before checking CI"
        ))
        .build()
}

fn declare_pr_checks_wait(
    server_state: &Arc<ServerState>,
    execution_id: &str,
    pr_url: &str,
    timeout_secs: u64,
) -> Result<DeclaredWaitGuard, String> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let declared_after_seq = Some(server_state.accepted_hook_seq.load(Ordering::SeqCst));
    match server_state.wait_registry.share_or_declare_with(
        boss_engine_completion::wait_registry::DeclareWaitInput::builder()
            .execution_id(execution_id)
            .reason("waiting on shared CI results")
            .waiting_on(pr_url)
            .duration_secs(timeout_secs)
            .now_epoch_secs(now)
            .maybe_declared_after_seq(declared_after_seq)
            .refund_unused(true)
            .build(),
    ) {
        Ok(record) => {
            let server_state = server_state.clone();
            boss_task_scope::spawn({
                let state = server_state.clone();
                async move {
                    state.broadcast_live_worker_states().await;
                }
            });
            Ok(DeclaredWaitGuard {
                registry: server_state.wait_registry.clone(),
                server_state,
                execution_id: execution_id.to_owned(),
                holder_id: record.holder_id,
            })
        }
        Err(err) => {
            tracing::warn!(
                execution_id,
                pr_url,
                ?err,
                "get_pr_checks: cannot protect CI wait with a nudge hold"
            );
            Err(format!("CI wait cannot be protected: {err}"))
        }
    }
}

fn view_from_observation(pr_url: &str, observation: &CiObservation) -> PrChecksView {
    let observed_at = epoch_secs_string(observation.observed_at);
    match &observation.result {
        Ok(checks) => {
            let outcome = outcome_from_checks(checks);
            PrChecksView::builder()
                .outcome(outcome)
                .checks(checks.checks.iter().map(check_view).collect())
                .maybe_completeness(completeness_label(&checks.completeness))
                .maybe_completeness_reason(completeness_reason(&checks.completeness))
                .maybe_head_sha(observation.head_sha.clone())
                .maybe_observed_at(observed_at)
                .pr_url(pr_url)
                .build()
        }
        Err(error) => PrChecksView::builder()
            .outcome(PrChecksOutcome::Error)
            .error(error.clone())
            .maybe_head_sha(observation.head_sha.clone())
            .maybe_observed_at(observed_at)
            .pr_url(pr_url)
            .build(),
    }
}

fn outcome_from_checks(checks: &CiChecks) -> PrChecksOutcome {
    if !matches!(checks.completeness, CiCompleteness::Complete) {
        return PrChecksOutcome::NoData;
    }
    if !checks.settled() {
        return PrChecksOutcome::Pending;
    }
    match &checks.required_status {
        OpenPrCiStatus::Clean => PrChecksOutcome::Pass,
        OpenPrCiStatus::Failing { .. } => PrChecksOutcome::Fail,
        OpenPrCiStatus::InFlight => PrChecksOutcome::Pending,
    }
}

fn check_view(check: &boss_observation_contracts::ci_observations::CiCheck) -> PrCheckView {
    let (verdict, fail_conclusion) = match &check.verdict {
        LeafVerdict::Pass => ("pass", None),
        LeafVerdict::Fail { conclusion } => ("fail", Some(conclusion.as_str())),
        LeafVerdict::InFlight => ("in_flight", None),
    };
    let role = match check.role {
        CheckRole::Ci => "ci",
        CheckRole::Review => "review",
        CheckRole::MergeQueue => "merge_queue",
    };
    PrCheckView::builder()
        .name(&check.name)
        .required(check.required)
        .role(role)
        .verdict(verdict)
        .maybe_conclusion(check.conclusion.as_deref().or(fail_conclusion))
        .maybe_details_url(check.details_url.clone())
        .maybe_status(check.status.clone())
        .build()
}

fn completeness_label(completeness: &CiCompleteness) -> Option<String> {
    Some(
        match completeness {
            CiCompleteness::Complete => "complete",
            CiCompleteness::Incomplete { .. } => "incomplete",
            CiCompleteness::Missing => "missing",
        }
        .to_owned(),
    )
}

fn completeness_reason(completeness: &CiCompleteness) -> Option<String> {
    match completeness {
        CiCompleteness::Incomplete { reason } => Some(reason.clone()),
        _ => None,
    }
}

fn unknown_head_view(pr_url: &str) -> PrChecksView {
    PrChecksView::builder()
        .outcome(PrChecksOutcome::NoData)
        .error("The latest pushed PR head is unknown. Publish with cube pr update or cube pr push, then retry.")
        .pr_url(pr_url)
        .build()
}

fn no_data_view(pr_url: &str) -> PrChecksView {
    PrChecksView::builder()
        .outcome(PrChecksOutcome::NoData)
        .pr_url(pr_url)
        .build()
}

fn wait_deadline_view(
    pr_url: &str,
    last: Option<PrChecksView>,
    waiting: bool,
    yield_before_retention: bool,
) -> PrChecksView {
    if waiting {
        if yield_before_retention {
            still_running_view(pr_url, last)
        } else {
            timeout_view(pr_url, last)
        }
    } else {
        last.unwrap_or_else(|| no_data_view(pr_url))
    }
}

pub const CI_STILL_RUNNING_MESSAGE: &str = "CI is still running; run this command again";

fn still_running_view(pr_url: &str, last: Option<PrChecksView>) -> PrChecksView {
    let mut view = last.unwrap_or_else(|| no_data_view(pr_url));
    view.outcome = PrChecksOutcome::Pending;
    if view.pr_url.is_none() {
        view.pr_url = Some(pr_url.to_owned());
    }
    if view.error.is_none() {
        view.error = Some(CI_STILL_RUNNING_MESSAGE.to_owned());
    }
    view
}

fn timeout_view(pr_url: &str, last: Option<PrChecksView>) -> PrChecksView {
    let mut view = last.unwrap_or_else(|| no_data_view(pr_url));
    view.outcome = PrChecksOutcome::Timeout;
    if view.pr_url.is_none() {
        view.pr_url = Some(pr_url.to_owned());
    }
    view
}

fn cancelled_view(pr_url: &str, last: Option<PrChecksView>) -> PrChecksView {
    let mut view = last.unwrap_or_else(|| no_data_view(pr_url));
    view.outcome = PrChecksOutcome::Cancelled;
    if view.pr_url.is_none() {
        view.pr_url = Some(pr_url.to_owned());
    }
    view
}

fn epoch_secs_string(at: SystemTime) -> Option<String> {
    at.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs().to_string())
}

pub(super) async fn handle_recheck_pr_checks(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RecheckPrChecks { work_item_id } = req else {
        unreachable!()
    };

    let task = match work_db.get_work_item(&work_item_id) {
        Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => task,
        Ok(_) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: "Check refresh applies only to tasks and chores.".to_owned(),
                },
            );
            return;
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };

    let (root_id, pr_url) = if task.kind == boss_protocol::TaskKind::Revision {
        let root_id = work_db
            .get_revision_chain_root_task_id(&task.id)
            .unwrap_or_else(|| task.id.clone());
        let pr_url = work_db
            .get_revision_chain_root_pr_url(&task.id)
            .or_else(|| task.revision_parent_pr_url.clone())
            .filter(|url| !url.trim().is_empty());
        (root_id, pr_url)
    } else {
        (
            task.id.clone(),
            task.pr_url.clone().filter(|url| !url.trim().is_empty()),
        )
    };

    let Some(pr_url) = pr_url else {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkError {
                message: "No pull request is bound to this item.".to_owned(),
            },
        );
        return;
    };

    let product_id = task.product_id.clone();
    let candidate = boss_work_db::PendingMergeCheck {
        work_item_id: root_id.clone(),
        product_id: product_id.clone(),
        pr_url: pr_url.clone(),
    };

    let now_secs = boss_engine_utils::epoch_time::now_epoch_secs();
    if !RecheckPrChecksBudget::global().try_acquire(&pr_url, now_secs) {
        tracing::debug!(
            work_item_id = %root_id,
            pr_url = %pr_url,
            "recheck_pr_checks: budget exhausted, returning stored runtime patch",
        );
        send_recheck_runtime_patch(
            &server_state,
            &work_db,
            &sink,
            &session_id,
            &request_id,
            RecheckPatchIds {
                product_id,
                work_item_id,
                root_id,
            },
            false,
        )
        .await;
        return;
    }

    if let Err(err) = boss_engine_merge_poller::reconcile_pr_on_demand(
        &work_db,
        server_state.merge_probe.as_ref(),
        server_state.publisher.as_ref(),
        &candidate,
    )
    .await
    {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkError {
                message: format!("Could not refresh checks: {err}"),
            },
        );
        return;
    }

    match work_db.ci_card_state(&root_id) {
        Ok("clear") => {
            boss_engine_merge_poller::remediation_push::publish_ci_failure_cleared(
                &work_db,
                server_state.publisher.as_ref(),
                &candidate,
            )
            .await;
        }
        Ok(_) => {
            if let Ok(Some(latest)) = work_db.latest_ci_remediation_for_pr(&root_id, &pr_url) {
                boss_engine_merge_poller::remediation_push::publish_ci_attempt(
                    &work_db,
                    server_state.publisher.as_ref(),
                    &latest,
                )
                .await;
            }
        }
        Err(err) => tracing::warn!(?err, work_item_id = %root_id, "recheck_pr_checks: could not read ci card state"),
    }

    send_recheck_runtime_patch(
        &server_state,
        &work_db,
        &sink,
        &session_id,
        &request_id,
        RecheckPatchIds {
            product_id,
            work_item_id,
            root_id,
        },
        true,
    )
    .await;
}

struct RecheckPatchIds {
    product_id: String,
    work_item_id: String,
    root_id: String,
}

async fn send_recheck_runtime_patch(
    server_state: &ServerState,
    work_db: &WorkDb,
    sink: &SessionSink,
    session_id: &str,
    request_id: &str,
    ids: RecheckPatchIds,
    publish_invalidation: bool,
) {
    let RecheckPatchIds {
        product_id,
        work_item_id,
        root_id,
    } = ids;
    let mut affected = vec![work_item_id.clone()];
    if root_id != work_item_id {
        affected.push(root_id);
    }
    let revision = if publish_invalidation {
        publish_runtime_work_invalidation(
            server_state,
            session_id,
            request_id,
            vec![work_product_topic(&product_id)],
            "pr_checks_rechecked",
            Some(product_id.clone()),
            affected.clone(),
        )
        .await
    } else {
        0
    };

    match work_db.get_work_runtime_patch(&product_id, &affected) {
        Ok(patch) => {
            boss_engine_runtime::board_invalidation_metrics::record_runtime_patch(
                &server_state.metrics,
                patch.items.len(),
            );
            send_response_with_revision(
                sink,
                request_id,
                revision,
                FrontendEvent::WorkRuntimePatch {
                    product_id,
                    items: patch.items,
                    absent: patch.absent,
                },
            );
        }
        Err(err) => send_work_error(sink, request_id, &err),
    }
}
