//! Persisted dispatch hold vocabulary shared by scheduling and reporting.
//!
//! Every work item that is waiting rather than running carries one of the
//! reasons below. The board, `bossctl dispatch stuck` and `bossctl dispatch
//! diagnose` all read the reason the engine's wait classifier produces
//! (`boss_work_db`'s `queued_wait`), and render the phrase from
//! [`dispatch_wait_phrase`]: there is no second vocabulary in a client.
//!
//! A reason is either one of the codes in [`DISPATCH_WAIT_REASON_CODES`] or a
//! sentence the scheduler wrote for one hold (the interactive cap, a workspace
//! lease, a chain hold naming the blocking task). [`DISPATCH_WAIT_REASON_UNCLASSIFIED`]
//! is the one code that is not a reason: it marks a wait the engine could not
//! name, which is a defect to surface rather than a state to explain.
//!
//! `tools/boss/docs/dispatch-wait-reasons.md` describes the reasons and what
//! happens to an unclassified wait.

use boss_protocol::WorkExecution;

/// The per-repository workspace lease limiter is at capacity.
pub const WAITING_FOR_WORKSPACE_REASON: &str = "Waiting for a workspace";

/// As many workers are already starting as the engine allows at once.
pub const WAITING_FOR_WORKER_STARTS_REASON: &str = "Waiting for other workers to finish starting";

/// Worker pool has no free slot this drain pass.
pub const DISPATCH_WAIT_REASON_POOL_EXHAUSTED: &str = "pool_exhausted";

/// An explicit board start found its pool at the hard cap and is waiting for
/// the first slot to free. Distinct from [`DISPATCH_WAIT_REASON_POOL_EXHAUSTED`]:
/// that is the same capacity wait for ordinary auto-dispatched rows.
pub const DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED: &str = "explicit_start_queued";

/// Global dispatch pause is holding this ready row.
pub const DISPATCH_WAIT_REASON_DISPATCH_PAUSED: &str = "dispatch_paused";

/// Automation pause is holding this automation-pool row.
pub const DISPATCH_WAIT_REASON_AUTOMATION_PAUSED: &str = "automation_paused";

/// A `progression` row is held `ready` because the engine cannot yet spawn a
/// progression agent (no worker kind of its own). Not a capacity wait: nothing
/// is short of slots, so it is deliberately absent from
/// [`is_capacity_wait_reason`].
pub const DISPATCH_WAIT_REASON_PROGRESSION_UNAVAILABLE: &str = "progression_unavailable";

/// A resume or successor row is held `ready` because the execution it recovers
/// from is finished but still holds its cube workspace lease, so that run's
/// unpublished work has not been preserved yet. Dispatching now would start
/// the row from trunk and strand the work. Not a capacity wait: nothing is
/// short of slots or workspaces, and the row stays held until the lease is
/// released (which preserves first), so it is deliberately absent from
/// [`is_capacity_wait_reason`].
pub const DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION: &str = "awaiting_predecessor_preservation";

/// Dispatch focus is holding an out-of-scope ready row.
pub use boss_protocol::DISPATCH_WAIT_REASON_FOCUS_MODE;

/// Another run on the same pull request is live, so this one waits its turn.
/// The scheduler persists a sentence naming the blocking task for this hold;
/// the bare code is its event-stream name and is kept labelled for rows that
/// carry it.
pub const DISPATCH_WAIT_REASON_CHAIN_SERIALIZED: &str = "chain_serialized";

/// [`DISPATCH_WAIT_REASON_CHAIN_SERIALIZED`] where the live run is an
/// automated review.
pub const DISPATCH_WAIT_REASON_CHAIN_SERIALIZED_REVIEW_HELD: &str = "chain_serialized_review_held";

/// The interactive pool is at its configured concurrency cap. Persisted as
/// [`interactive_cap_wait_reason`]'s sentence; the bare code is its
/// event-stream name.
pub const DISPATCH_WAIT_REASON_INTERACTIVE_CAP: &str = "interactive_concurrency_cap";

/// An unmet `blocks` prerequisite gates the row.
pub const DISPATCH_WAIT_REASON_WAITING_DEPENDENCY: &str = "waiting_dependency";

/// The row is a later task of a project whose earlier task has not yet reached
/// review or completion: the reconciler holds every project task but the first
/// incomplete one in `waiting_dependency`.
pub const DISPATCH_WAIT_REASON_PROJECT_ORDER: &str = "project_order";

/// The row is `ready` but its `dispatch_not_before` deadline is still ahead.
pub const DISPATCH_WAIT_REASON_NOT_BEFORE: &str = "not_before";

/// Provider quota reset gates dispatch without consuming a retry.
pub const DISPATCH_WAIT_REASON_DRIVER_QUOTA: &str = "driver_quota";
/// A driver's CLI refused to admit a launch (sign-in, policy, or version
/// refusal), so every driver the item may use is held. Independent of
/// [`DISPATCH_WAIT_REASON_DRIVER_QUOTA`]: it clears when the CLI is admitted
/// again, not at a quota reset time.
pub const DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION: &str = "driver_cli_admission";
/// A brief provider throttle keeps the same deterministic driver allocation.
pub const DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT: &str = "provider_rate_limit";
/// Kiro is at its adaptive credit-rate concurrency cap and no other eligible
/// driver can take this row. Distinct from [`DISPATCH_WAIT_REASON_DRIVER_QUOTA`]:
/// Kiro's share is unchanged and other Kiro work still runs up to the cap.
pub const DISPATCH_WAIT_REASON_KIRO_CONCURRENCY: &str = "kiro_concurrency";
/// Bedrock is at its concurrency cap and no other eligible driver can take
/// this row (for example an explicit `--driver bedrock` pin). Distinct from
/// [`DISPATCH_WAIT_REASON_DRIVER_QUOTA`]: Bedrock's share is unchanged and
/// other Bedrock work still runs up to the cap.
pub const DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY: &str = "bedrock_concurrency";
/// OpenRouter is at its stored worker maximum.
pub const DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY: &str = "openrouter_concurrency";
/// Bedrock's monthly dollar limit has been reached (or spend cannot be
/// established and the gate failed closed) and no other eligible driver can
/// take this row (for example an explicit `--driver bedrock` pin).
pub const DISPATCH_WAIT_REASON_BEDROCK_BUDGET: &str = "bedrock_budget";
pub const DISPATCH_WAIT_REASON_OPENROUTER_BUDGET: &str = "openrouter_budget";
/// The row is `ready` behind a `dispatch_not_before` stamped after a
/// pre-start or transient failure. Distinct from [`DISPATCH_WAIT_REASON_NOT_BEFORE`]
/// (a scheduled delay that is not a failure).
pub const DISPATCH_WAIT_REASON_FAILURE_BACKOFF: &str = "failure_backoff";

/// The row is `ready` behind a `dispatch_not_before` while a spoke host has
/// not yet said whether it granted the workspace lease. Not a failure: the
/// retry budget is untouched.
pub const DISPATCH_WAIT_REASON_HOST_LEASE_PARK: &str = "host_lease_park";

/// The row is about to be dispatched: either it is `ready` and no scheduler
/// pass has held it, or it is a queued card whose latest execution was
/// abandoned before a worker started and the reconciler will mint a
/// replacement. A `ready` row that stays here across scheduler passes is
/// reclassified as [`DISPATCH_WAIT_REASON_UNCLASSIFIED`].
pub const DISPATCH_WAIT_REASON_AWAITING_DISPATCH: &str = "awaiting_dispatch";

/// The dispatcher has claimed the execution and is preparing its launch.
pub const DISPATCH_WAIT_REASON_DISPATCHING: &str = "dispatching";
/// Cube is acquiring a workspace for the claimed execution.
pub const DISPATCH_WAIT_REASON_LEASING_WORKSPACE: &str = "leasing_workspace";
/// The workspace has been acquired and is being positioned for the worker.
pub const DISPATCH_WAIT_REASON_PREPARING_WORKSPACE: &str = "preparing_workspace";

/// Startup preflight (boot recovery, the local capability probe, or a failed
/// runtime check) is holding every local dispatch.
pub const DISPATCH_WAIT_REASON_PREFLIGHT_HOLD: &str = "dispatch_preflight";

/// The row's task has automatic start switched off, so the reconciler leaves
/// its queued execution alone until it is started explicitly.
pub const DISPATCH_WAIT_REASON_AUTOSTART_OFF: &str = "autostart_off";

/// Nothing is queued because the item is human-driven: no agent ever starts.
pub const DISPATCH_WAIT_REASON_HUMAN_DRIVEN: &str = "human_driven";

/// Nothing is queued because the item is deferred until it is approved.
pub const DISPATCH_WAIT_REASON_DEFERRED: &str = "deferred";

/// Nothing is queued because the item, its project or its parent is parked.
pub const DISPATCH_WAIT_REASON_PARKED: &str = "parked";

/// An unstarted plan entry is waiting while an open PR corrects its design plan.
pub const DISPATCH_WAIT_REASON_PLAN_CORRECTION: &str = "plan_correction";

/// Nothing is queued because no repository resolves for the item.
pub const DISPATCH_WAIT_REASON_REPO_UNRESOLVED: &str = "repo_unresolved";

/// Nothing is queued because the item's pull request is already open: review
/// and merge handling own the next step.
pub const DISPATCH_WAIT_REASON_PR_OPEN: &str = "pr_open";

/// Nothing is queued because the item's last run ended and the engine never
/// starts a replacement on its own.
pub const DISPATCH_WAIT_REASON_RUN_ENDED: &str = "run_ended";

/// Nothing is queued because the revision's parent task has no pull request
/// to push to yet.
pub const DISPATCH_WAIT_REASON_AWAITING_PARENT_PR: &str = "awaiting_parent_pr";

/// The item is `active` with no run pending or live: its worker ended and the
/// orphan sweep will start a replacement.
pub const DISPATCH_WAIT_REASON_AWAITING_REDISPATCH: &str = "awaiting_redispatch";

/// The item is `active` with no run pending or live because its pull request
/// is with review and merge handling, which owns the next step.
pub const DISPATCH_WAIT_REASON_AWAITING_REVIEW: &str = "awaiting_review";

/// The review admission pass has not reserved reviewers yet.
pub const DISPATCH_WAIT_REASON_REVIEW_RESERVATION: &str = "review_reservation";
/// A review batch is collecting or applying its verdicts.
pub const DISPATCH_WAIT_REASON_REVIEW_BATCH: &str = "review_batch";
/// The current head has a clean internal verdict; checks and merge handling own it.
pub const DISPATCH_WAIT_REASON_REVIEW_COMPLETE: &str = "review_complete";
/// A findings revision has not delivered yet.
pub const DISPATCH_WAIT_REASON_REVISION_PENDING: &str = "revision_pending";
/// A human review decision is required.
pub const DISPATCH_WAIT_REASON_HUMAN_REVIEW: &str = "human_review";
/// Review is complete and merge handling owns the next step.
pub const DISPATCH_WAIT_REASON_AWAITING_MERGE: &str = "awaiting_merge";
/// Nothing is left but the merge, and the pull request conflicts with its
/// base. The conflict is recorded and deliberately not resolved yet; it is
/// resolved when a merge is requested.
pub const DISPATCH_WAIT_REASON_CONFLICT_DEFERRED: &str = "conflict_deferred";
/// A worker deliberately stopped for a person to decide the next step.
pub const DISPATCH_WAIT_REASON_DELIBERATE_PARK: &str = "deliberate_park";

/// The item is `active` with no run pending or live because a dispatch
/// failure (the churn guard, a deliberate park) is holding it.
pub const DISPATCH_WAIT_REASON_DISPATCH_FAILED: &str = "dispatch_failed";

/// Cube refused repository state that requires repair before the item can restart.
pub const DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED: &str =
    crate::attention_kinds::WORKSPACE_POSITIONING_REFUSED;

/// The item is `active` with no run pending or live because worker recovery
/// gave up and raised an attention item for a person.
pub const DISPATCH_WAIT_REASON_RECOVERY_ATTENTION: &str = "recovery_attention";

/// The engine could not name why the item is waiting. Never a reason in its
/// own right: it is reported as an anomaly (logged, and raised as a
/// `dispatch_wait_unclassified` attention item), and the card says the item is
/// in an unexpected state.
pub use boss_protocol::DISPATCH_WAIT_REASON_UNCLASSIFIED;

/// Every code a waiting item can carry, paired with the phrase shown for it.
/// A code added without a phrase here does not compile into a label: it is
/// reported as [`DISPATCH_WAIT_REASON_UNCLASSIFIED`], so a new hold cannot
/// reach a card as a bare identifier.
pub const DISPATCH_WAIT_REASON_CODES: &[(&str, &str)] = &[
    (DISPATCH_WAIT_REASON_DRIVER_QUOTA, "Waiting for driver quota reset"),
    (
        DISPATCH_WAIT_REASON_DRIVER_CLI_ADMISSION,
        "Waiting for driver CLI admission",
    ),
    (
        DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
        "Waiting for provider rate limit",
    ),
    (
        DISPATCH_WAIT_REASON_KIRO_CONCURRENCY,
        "Waiting for Kiro concurrency headroom",
    ),
    (
        DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY,
        "Waiting for Bedrock concurrency headroom",
    ),
    (
        DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY,
        "Waiting for OpenRouter concurrency headroom",
    ),
    (
        DISPATCH_WAIT_REASON_BEDROCK_BUDGET,
        "Waiting for Bedrock monthly dollar limit reset",
    ),
    (
        DISPATCH_WAIT_REASON_OPENROUTER_BUDGET,
        "Waiting for OpenRouter weekly dollar limit reset",
    ),
    (
        DISPATCH_WAIT_REASON_DISPATCHING,
        "dispatching: preparing the worker launch",
    ),
    (
        DISPATCH_WAIT_REASON_LEASING_WORKSPACE,
        "dispatching: leasing a workspace",
    ),
    (
        DISPATCH_WAIT_REASON_PREPARING_WORKSPACE,
        "dispatching: preparing the worker workspace",
    ),
    (
        DISPATCH_WAIT_REASON_REVIEW_COMPLETE,
        "review complete; waiting for checks and merge handling",
    ),
    (
        DISPATCH_WAIT_REASON_REVISION_PENDING,
        "waiting for its findings revision to finish",
    ),
    (DISPATCH_WAIT_REASON_HUMAN_REVIEW, "waiting for a human review decision"),
    (
        DISPATCH_WAIT_REASON_REVIEW_RESERVATION,
        "waiting for a review reservation",
    ),
    (DISPATCH_WAIT_REASON_REVIEW_BATCH, "a review batch is in progress"),
    (
        DISPATCH_WAIT_REASON_AWAITING_MERGE,
        "waiting for its pull request to merge",
    ),
    (
        DISPATCH_WAIT_REASON_CONFLICT_DEFERRED,
        "conflicted; the conflict will be resolved when a merge is requested",
    ),
    (
        DISPATCH_WAIT_REASON_DELIBERATE_PARK,
        "its worker stopped; waiting for a person",
    ),
    (DISPATCH_WAIT_REASON_POOL_EXHAUSTED, "worker pool full"),
    (DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED, "waiting for a worker slot"),
    (DISPATCH_WAIT_REASON_DISPATCH_PAUSED, "dispatch paused"),
    (DISPATCH_WAIT_REASON_AUTOMATION_PAUSED, "automation paused"),
    (DISPATCH_WAIT_REASON_FOCUS_MODE, "outside the dispatch focus set"),
    (
        DISPATCH_WAIT_REASON_PROGRESSION_UNAVAILABLE,
        "the engine cannot start progression agents yet",
    ),
    (
        DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION,
        "waiting for the previous run's work to be preserved",
    ),
    (
        DISPATCH_WAIT_REASON_CHAIN_SERIALIZED,
        "another run on the same pull request is in progress",
    ),
    (
        DISPATCH_WAIT_REASON_CHAIN_SERIALIZED_REVIEW_HELD,
        "an automated review of the same pull request is in progress",
    ),
    (
        DISPATCH_WAIT_REASON_INTERACTIVE_CAP,
        "the interactive worker cap is reached",
    ),
    (DISPATCH_WAIT_REASON_WAITING_DEPENDENCY, "waiting for a dependency"),
    (
        DISPATCH_WAIT_REASON_PROJECT_ORDER,
        "waiting for an earlier task in its project",
    ),
    (
        DISPATCH_WAIT_REASON_NOT_BEFORE,
        "held until its scheduled dispatch time",
    ),
    (DISPATCH_WAIT_REASON_FAILURE_BACKOFF, "retrying after error"),
    (
        DISPATCH_WAIT_REASON_HOST_LEASE_PARK,
        "waiting for the host to confirm the workspace lease",
    ),
    (
        DISPATCH_WAIT_REASON_AWAITING_DISPATCH,
        "ready for the dispatcher's next pass",
    ),
    (
        DISPATCH_WAIT_REASON_PREFLIGHT_HOLD,
        "engine startup checks are holding dispatch",
    ),
    (
        DISPATCH_WAIT_REASON_AUTOSTART_OFF,
        "automatic start is off; start it to queue it",
    ),
    (DISPATCH_WAIT_REASON_HUMAN_DRIVEN, "human-driven; no agent will start"),
    (DISPATCH_WAIT_REASON_DEFERRED, "deferred until it is approved to start"),
    (DISPATCH_WAIT_REASON_PARKED, "parked"),
    (DISPATCH_WAIT_REASON_PLAN_CORRECTION, "waiting for a plan correction"),
    (
        DISPATCH_WAIT_REASON_REPO_UNRESOLVED,
        "no repository resolves for dispatch",
    ),
    (
        DISPATCH_WAIT_REASON_PR_OPEN,
        "its pull request is open, so no new run is queued",
    ),
    (
        DISPATCH_WAIT_REASON_RUN_ENDED,
        "its last run ended; start it again to queue a new run",
    ),
    (
        DISPATCH_WAIT_REASON_AWAITING_PARENT_PR,
        "waiting for the parent task to open its pull request",
    ),
    (
        DISPATCH_WAIT_REASON_AWAITING_REDISPATCH,
        "its worker ended; the engine will start a new run",
    ),
    (
        DISPATCH_WAIT_REASON_AWAITING_REVIEW,
        "its pull request is with review and merge handling",
    ),
    (
        DISPATCH_WAIT_REASON_DISPATCH_FAILED,
        "held after a dispatch failure; see the failure on the card",
    ),
    (
        DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED,
        "Workspace blocked: resolve the positioning refusal; the item restarts once it clears",
    ),
    (
        DISPATCH_WAIT_REASON_RECOVERY_ATTENTION,
        "worker recovery gave up; waiting for a person",
    ),
    (
        DISPATCH_WAIT_REASON_UNCLASSIFIED,
        "the engine has no reason recorded for this wait",
    ),
];

/// Suffix appended to [`DISPATCH_WAIT_REASON_REVIEW_RESERVATION`] only when
/// a recorded capacity deferral (or equivalent authoritative capacity
/// state) recorded a full pool at the last admission attempt. It is not a
/// claim about current capacity; the admission sweep owns the retry.
pub const REVIEW_RESERVATION_CAPACITY_SUFFIX: &str = " (last admission attempt: review pool full)";

/// Phrase for a `review_reservation` wait. The capacity suffix is added only
/// when `pool_full` is true.
pub fn review_reservation_wait_label(pool_full: bool) -> String {
    let base = dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_RESERVATION);
    if pool_full {
        format!("{base}{REVIEW_RESERVATION_CAPACITY_SUFFIX}")
    } else {
        base
    }
}

/// Shared next-actor projection for card and merge waits. Unknown reasons
/// remain owned by Boss until the engine can classify them more precisely.
/// An unclassified or empty reason is an anomaly a person has to look at;
/// an open-PR wait names a person because the work is ready for their review
/// and merge decision rather than another automatic dispatch.
pub fn actor_for_wait_reason(reason: &str) -> &'static str {
    use boss_protocol::{NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN};
    match reason {
        DISPATCH_WAIT_REASON_DISPATCH_PAUSED
        | DISPATCH_WAIT_REASON_AUTOMATION_PAUSED
        | DISPATCH_WAIT_REASON_FOCUS_MODE
        | DISPATCH_WAIT_REASON_AUTOSTART_OFF
        | DISPATCH_WAIT_REASON_HUMAN_DRIVEN
        | DISPATCH_WAIT_REASON_DEFERRED
        | DISPATCH_WAIT_REASON_PARKED
        | DISPATCH_WAIT_REASON_REPO_UNRESOLVED
        | DISPATCH_WAIT_REASON_RUN_ENDED
        | DISPATCH_WAIT_REASON_PR_OPEN
        | DISPATCH_WAIT_REASON_HUMAN_REVIEW
        | DISPATCH_WAIT_REASON_DELIBERATE_PARK
        | DISPATCH_WAIT_REASON_DISPATCH_FAILED
        | DISPATCH_WAIT_REASON_WORKSPACE_POSITIONING_REFUSED
        | DISPATCH_WAIT_REASON_RECOVERY_ATTENTION
        | DISPATCH_WAIT_REASON_UNCLASSIFIED
        | "" => NEXT_ACTOR_HUMAN,
        DISPATCH_WAIT_REASON_NOT_BEFORE
        | DISPATCH_WAIT_REASON_HOST_LEASE_PARK
        | DISPATCH_WAIT_REASON_DRIVER_QUOTA
        | DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT
        | DISPATCH_WAIT_REASON_KIRO_CONCURRENCY
        | DISPATCH_WAIT_REASON_BEDROCK_CONCURRENCY
        | DISPATCH_WAIT_REASON_OPENROUTER_CONCURRENCY
        | DISPATCH_WAIT_REASON_BEDROCK_BUDGET
        | DISPATCH_WAIT_REASON_OPENROUTER_BUDGET => NEXT_ACTOR_EXTERNAL,
        _ => NEXT_ACTOR_BOSS,
    }
}

/// The phrase for a wait code, or `None` when `reason` is not a known code.
pub fn dispatch_wait_code_label(reason: &str) -> Option<&'static str> {
    DISPATCH_WAIT_REASON_CODES
        .iter()
        .find(|(code, _)| *code == reason)
        .map(|(_, label)| *label)
}

/// Whether `reason` has the shape of a code (`snake_case`) but no phrase. Such
/// a value is a hold nobody named: it must be reported as unclassified, never
/// rendered as an identifier.
pub fn is_unlabelled_wait_code(reason: &str) -> bool {
    dispatch_wait_code_label(reason).is_none()
        && !reason.is_empty()
        && reason
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The phrase a waiting item shows for `reason`: the registered phrase for a
/// code, and the scheduler's own sentence otherwise.
pub fn dispatch_wait_phrase(reason: &str) -> String {
    match dispatch_wait_code_label(reason) {
        Some(label) => label.to_owned(),
        None if is_unlabelled_wait_code(reason) => format!(
            "{} (unrecognised wait code `{reason}`)",
            dispatch_wait_code_label(DISPATCH_WAIT_REASON_UNCLASSIFIED).unwrap_or_default()
        ),
        None => reason.to_owned(),
    }
}

/// Card phrase for a failure-backoff wait. `attempt` is the upcoming
/// attempt (failed count + 1), matching `Retrying after error (attempt 4)`
/// when three attempts have already failed.
pub fn failure_backoff_wait_label(attempt: i64) -> String {
    format!("Retrying after error (attempt {attempt})")
}

/// Join display names for a dispatch-focus set. An empty list is a focus
/// that has no resolvable project or product name.
pub fn join_focus_names(names: &[String]) -> String {
    match names {
        [] => "another project".to_owned(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        rest => {
            let last = &rest[rest.len() - 1];
            format!("{} and {last}", rest[..rest.len() - 1].join(", "))
        }
    }
}

/// Outstanding required CI at the current PR head. `check_names` is empty
/// when the engine knows CI is not green but has no check names yet.
pub fn waiting_on_ci_label(check_names: &[String]) -> String {
    if check_names.is_empty() {
        "Waiting on CI".to_owned()
    } else {
        format!("Waiting on CI ({})", check_names.join(", "))
    }
}

/// What still has to happen for the current PR head besides CI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewHeadReview {
    /// The current head's review is complete.
    Complete,
    /// A review of the current head is queued or running.
    Live,
    /// A review of the current head is ready but held by dispatch focus.
    FocusHeld { names: Vec<String> },
}

/// Caption listing the outstanding blockers for the current PR head. The
/// engine owns this sentence; the app renders it as given.
pub fn review_head_wait_label(ci_names: Option<&[String]>, review: ReviewHeadReview) -> String {
    match (ci_names, review) {
        (None, ReviewHeadReview::Complete) => dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_COMPLETE),
        (Some(ci), ReviewHeadReview::Complete) => waiting_on_ci_label(ci),
        (None, ReviewHeadReview::Live) => dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH),
        (Some(ci), ReviewHeadReview::Live) => {
            format!("{} and an AI review of the latest push", waiting_on_ci_label(ci))
        }
        (None, ReviewHeadReview::FocusHeld { names }) => {
            format!(
                "Waiting on focus — AI review held while focus is on {}",
                join_focus_names(&names)
            )
        }
        (Some(ci), ReviewHeadReview::FocusHeld { names }) => {
            format!(
                "{} — AI review held while focus is on {}",
                waiting_on_ci_label(ci),
                join_focus_names(&names)
            )
        }
    }
}

/// User-visible interactive-cap hold text. Lease-pending slots are
/// never called "working".
pub fn interactive_cap_wait_reason(working: usize, lease_pending: usize) -> String {
    if lease_pending == 0 {
        format!("Waiting for an available worker ({working} working)")
    } else {
        format!("Waiting for an available worker ({working} working, {lease_pending} waiting for a workspace)")
    }
}

/// Whether a persisted hold is due to capacity or an operator scheduling pause.
pub fn is_capacity_wait_reason(reason: &str) -> bool {
    matches!(
        reason,
        WAITING_FOR_WORKSPACE_REASON
            | WAITING_FOR_WORKER_STARTS_REASON
            | DISPATCH_WAIT_REASON_POOL_EXHAUSTED
            | DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED
            | DISPATCH_WAIT_REASON_DISPATCH_PAUSED
            | DISPATCH_WAIT_REASON_AUTOMATION_PAUSED
            | DISPATCH_WAIT_REASON_FOCUS_MODE
    ) || reason.starts_with("Waiting for an available worker (")
}

/// A waiting item the engine has not explained: either it could not be
/// classified at all, or it is a `ready` row no scheduler pass has claimed or
/// held yet. The scheduler heartbeat reports one that stays unexplained.
#[derive(Debug, Clone)]
pub struct UnexplainedWait {
    pub work_item_id: String,
    /// The pending execution, or `None` when the item is queued on the board
    /// with no execution at all.
    pub execution: Option<WorkExecution>,
    /// [`DISPATCH_WAIT_REASON_UNCLASSIFIED`] or
    /// [`DISPATCH_WAIT_REASON_AWAITING_DISPATCH`].
    pub reason: String,
    /// The owning task's status, when the work item is a task.
    pub task_status: Option<String>,
}

impl UnexplainedWait {
    /// Stable identity of this wait across heartbeats: the execution when
    /// there is one, the work item otherwise.
    pub fn key(&self) -> String {
        match &self.execution {
            Some(execution) => execution.id.clone(),
            None => format!("item:{}", self.work_item_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_actor_for_unclassified_empty_and_pr_open() {
        use boss_protocol::NEXT_ACTOR_HUMAN;
        assert_eq!(actor_for_wait_reason(DISPATCH_WAIT_REASON_PR_OPEN), NEXT_ACTOR_HUMAN);
        assert_eq!(
            actor_for_wait_reason(DISPATCH_WAIT_REASON_UNCLASSIFIED),
            NEXT_ACTOR_HUMAN
        );
        assert_eq!(actor_for_wait_reason(""), NEXT_ACTOR_HUMAN);
    }

    #[test]
    fn capacity_recognizes_persisted_text_and_not_event_codes() {
        for reason in [
            WAITING_FOR_WORKSPACE_REASON.to_owned(),
            WAITING_FOR_WORKER_STARTS_REASON.to_owned(),
            interactive_cap_wait_reason(8, 0),
            interactive_cap_wait_reason(6, 2),
            DISPATCH_WAIT_REASON_POOL_EXHAUSTED.to_owned(),
            DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED.to_owned(),
            DISPATCH_WAIT_REASON_DISPATCH_PAUSED.to_owned(),
            DISPATCH_WAIT_REASON_AUTOMATION_PAUSED.to_owned(),
            DISPATCH_WAIT_REASON_FOCUS_MODE.to_owned(),
        ] {
            assert!(is_capacity_wait_reason(&reason), "{reason}");
        }
        for reason in [
            "interactive_concurrency_cap",
            "slot_busy",
            "waiting_dependency",
            DISPATCH_WAIT_REASON_PROGRESSION_UNAVAILABLE,
            DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION,
        ] {
            assert!(!is_capacity_wait_reason(reason), "{reason}");
        }
    }

    /// Words that say an item is waiting without saying why. A phrase built
    /// only from these would be the "reason unknown" line under another name.
    const VAGUE: &[&str] = &["unknown", "waiting", "pending", "queued", "held", "blocked"];

    #[test]
    fn review_reservation_label_adds_capacity_suffix_only_when_full() {
        assert_eq!(review_reservation_wait_label(false), "waiting for a review reservation");
        assert_eq!(
            review_reservation_wait_label(true),
            "waiting for a review reservation (last admission attempt: review pool full)"
        );
    }

    #[test]
    fn every_wait_code_has_one_specific_phrase() {
        let mut seen = std::collections::HashSet::new();
        for (code, label) in DISPATCH_WAIT_REASON_CODES {
            assert!(seen.insert(*code), "wait code {code} is registered twice");
            assert_eq!(dispatch_wait_phrase(code), *label);
            assert!(!label.to_lowercase().contains("unknown"), "{code}: {label}");
            assert!(
                !VAGUE.contains(&label.to_lowercase().trim_end_matches('.')),
                "{code} is labelled with the bare word `{label}`, which names no reason"
            );
            assert!(
                *code == DISPATCH_WAIT_REASON_PARKED || label.split_whitespace().count() >= 2,
                "{code}: `{label}` is too short to name a reason"
            );
        }
    }

    #[test]
    fn scheduler_sentences_pass_through_and_unnamed_codes_do_not() {
        let sentence = interactive_cap_wait_reason(3, 0);
        assert_eq!(dispatch_wait_phrase(&sentence), sentence);
        assert_eq!(
            dispatch_wait_phrase(WAITING_FOR_WORKSPACE_REASON),
            WAITING_FOR_WORKSPACE_REASON
        );
        assert!(!is_unlabelled_wait_code(&sentence));

        // A hold recorded under a code nobody gave a phrase is not rendered
        // as that identifier: it reads as the unclassified anomaly it is.
        assert!(is_unlabelled_wait_code("some_new_hold"));
        let phrase = dispatch_wait_phrase("some_new_hold");
        assert!(
            phrase.starts_with(dispatch_wait_code_label(DISPATCH_WAIT_REASON_UNCLASSIFIED).unwrap()),
            "{phrase}"
        );
        assert!(phrase.contains("some_new_hold"), "{phrase}");
        assert!(!is_unlabelled_wait_code(DISPATCH_WAIT_REASON_FOCUS_MODE));
    }

    #[test]
    fn failure_backoff_label_names_the_upcoming_attempt() {
        assert_eq!(failure_backoff_wait_label(4), "Retrying after error (attempt 4)");
    }

    #[test]
    fn review_head_captions_name_each_blocker_combination() {
        assert_eq!(join_focus_names(&[]), "another project");
        assert_eq!(join_focus_names(&["Alpha".into()]), "Alpha");
        assert_eq!(join_focus_names(&["Alpha".into(), "Beta".into()]), "Alpha and Beta");
        assert_eq!(
            join_focus_names(&["Alpha".into(), "Beta".into(), "Gamma".into()]),
            "Alpha, Beta and Gamma"
        );

        assert_eq!(waiting_on_ci_label(&[]), "Waiting on CI");
        assert_eq!(
            waiting_on_ci_label(&["bazel-build-test".into()]),
            "Waiting on CI (bazel-build-test)"
        );

        assert_eq!(
            review_head_wait_label(None, ReviewHeadReview::Complete),
            "review complete; waiting for checks and merge handling"
        );
        assert_eq!(
            review_head_wait_label(Some(&["bazel-build-test".into()]), ReviewHeadReview::Complete),
            "Waiting on CI (bazel-build-test)"
        );
        assert_eq!(
            review_head_wait_label(None, ReviewHeadReview::Live),
            dispatch_wait_phrase(DISPATCH_WAIT_REASON_REVIEW_BATCH)
        );
        assert_eq!(
            review_head_wait_label(Some(&[]), ReviewHeadReview::Live),
            "Waiting on CI and an AI review of the latest push"
        );
        assert_eq!(
            review_head_wait_label(
                None,
                ReviewHeadReview::FocusHeld {
                    names: vec!["Other Project".into()]
                }
            ),
            "Waiting on focus — AI review held while focus is on Other Project"
        );
        assert_eq!(
            review_head_wait_label(
                Some(&["bazel-build-test".into()]),
                ReviewHeadReview::FocusHeld {
                    names: vec!["Other Project".into()]
                }
            ),
            "Waiting on CI (bazel-build-test) — AI review held while focus is on Other Project"
        );
    }
}
