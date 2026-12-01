//! What the merge poller hands to, and gets back from, the write that stores
//! one PR probe on its task row (`pr_flow`'s `update_task_pr_poll_state`),
//! and the two read shapes built from those columns.

/// Argument bundle for [`crate::WorkDb::update_task_pr_poll_state`] — grouped to
/// keep the method under clippy's `too_many_arguments` threshold rather than
/// passing six positional `Option<&str>`/`&str` params.
#[derive(Debug, Clone, Copy, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct PrPollStateInput<'a> {
    /// Origin of the observation, included in per-row state transition logs.
    #[builder(default = "unspecified")]
    pub caller: &'a str,
    pub ci_required_state: &'a str,
    pub review_required_state: &'a str,
    pub ci_required_detail: Option<&'a str>,
    pub review_required_detail: Option<&'a str>,
    pub merge_queue_state: Option<&'a str>,
    pub merge_queue_detail: Option<&'a str>,
    /// Raw GitHub mergeability (`"mergeable"` / `"conflicting"` / `"unknown"`)
    /// for this probe, independent of CI/review/merge-queue state — see
    /// `Task::pr_mergeable_state`. Defaults to `""` via `#[derive(Default)]`,
    /// matching the `ci_required_state`/`review_required_state` convention of
    /// treating an empty string as "not yet probed" at the DB layer (the
    /// protocol layer instead normalizes empty to `None`, per `map_task`).
    pub pr_mergeable_state: &'a str,
    /// GitHub's raw `mergeStateStatus` for this probe (`"CLEAN"`,
    /// `"DIRTY"`, `"BLOCKED"`, `"BEHIND"`, `"UNSTABLE"`, `"UNKNOWN"`) — see
    /// `tasks.pr_merge_state_status`'s migration doc for the stored column.
    /// `None` when the probe didn't carry one (rare). Missing / UNKNOWN
    /// observations retain a known value. Backs `boss pr status`.
    pub pr_merge_state_status: Option<&'a str>,
    /// The PR's `headRefOid` at probe time. `None` when GitHub didn't
    /// report one. Backs `boss pr status`'s `head_sha` field with the
    /// current observed head, distinct from
    /// `WorkExecution::pr_head_before` (the snapshot at a specific
    /// execution's run start).
    pub pr_head_sha: Option<&'a str>,
    /// GitHub's `updatedAt` for the PR at probe time (RFC 3339). `None` when
    /// GitHub didn't report one; the stored value is then kept. Backs
    /// `Task::pr_updated_at`, the Review column's Pending-section recency key.
    pub pr_updated_at: Option<&'a str>,
    /// When `true`, `merge_queue_state`/`merge_queue_detail` are left
    /// untouched regardless of the values above. Used for Trunk-owned rows
    /// and a GitHub-native intent's empty first observation; both have a
    /// separate authoritative owner for their next lane transition. Defaults
    /// to `false` (the pre-existing behaviour) via `#[derive(Default)]`.
    pub preserve_merge_queue_state: bool,
}

/// Result of [`crate::WorkDb::get_pr_status_snapshot`] — the columns the merge
/// poller (or a `boss pr status --refresh` call) last observed for a task's
/// PR. Every field beyond `pr_url` is `None` until at least one probe has
/// run. `app::pr_status` maps this into the wire-level `PrStatusView`.
#[derive(Debug, Clone, Default)]
pub struct PrStatusSnapshot {
    pub pr_url: Option<String>,
    pub mergeable: Option<String>,
    pub merge_state_status: Option<String>,
    pub head_sha: Option<String>,
    pub observed_at: Option<String>,
}

/// Outcome of [`crate::WorkDb::update_task_pr_poll_state`].
#[derive(Debug, Clone)]
pub struct PrPollStateOutcome {
    /// `true` when the CI, review, or merge-queue state actually changed
    /// (so the caller should emit a `pr_poll_state_updated` event).
    pub changed: bool,
    /// The `ci_required_state` value stored *before* this update, or `None`
    /// when the column was NULL / the row was absent. Lets the caller detect
    /// a `fail → success` transition and clear a stale "ci failing" badge.
    pub prior_ci_state: Option<String>,
    /// The `merge_queue_state` value stored *before* this update, or `None`
    /// when the column was NULL / the row was absent. Lets the caller detect
    /// merge-queue entry/exit (`_ → "queued"` or `"queued" → _`) and trigger
    /// a whole-queue renumbering pass (`merge_poller::renumber_merge_queue`)
    /// rather than patching only this row.
    pub prior_merge_queue_state: Option<String>,
    /// The `merge_queue_state` the row holds *after* this update. It is the
    /// prior value, not the probe's, whenever the stored lane was preserved:
    /// at the caller's request, or because a merge request is resolving a
    /// conflict or has just been stopped. Report lane changes from this, not
    /// from the probe, or a preserved lane reads as a change on every poll.
    pub merge_queue_state: Option<String>,
}
