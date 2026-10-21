/// Sliding window for the merge-conflict churn-guard heuristic
/// (`merge-conflict-handling-in-review.md` Q6 / Phase 6 #16): the
/// 4th `conflict_resolutions` row for a given work item inside one
/// hour is created as `abandoned` instead of `pending`.
pub const CHURN_GUARD_WINDOW_SECS: i64 = 60 * 60;
/// Trailing-window count at which the next attempt is pre-abandoned.
/// The first 3 attempts inside `CHURN_GUARD_WINDOW_SECS` go live; the
/// 4th trips the guard.
pub const CHURN_GUARD_THRESHOLD: i64 = 3;
/// `failure_reason` stamped on the pre-abandoned row.
pub const CHURN_GUARD_REASON: &str = "churn_threshold_exceeded";
/// An inline ladder attempt interrupted by process restart, not a failed resolution.
pub const CONFLICT_RESTART_ORPHAN_REASON: &str = "engine_restart_orphaned_ladder_attempt";
/// `conflict_resolutions.event_source` stamped on mechanical-rebase rows
/// created by a Merge click on a CI-blocked card whose branch is behind base.
/// Excluded from conflict churn-guard budgets, conflict-ladder outcome
/// telemetry, and conflict remediation lists unless the rebase actually hits
/// a conflict and is promoted to `review_watch`.
pub const CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE: &str = "ci_merge_rebase";
/// `conflict_resolutions.event_source` stamped on attempts opened because the
/// merge queue evicted the PR for a merge conflict. The evidence is the
/// queue's, not GitHub's: the PR head can read `MERGEABLE` for the whole
/// episode, so a clean mergeability probe does not retire such an attempt
/// until its revision has come to rest (see `signal_retirement`). Counts
/// toward the conflict churn guard like any other conflict attempt.
pub const CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION: &str = "trunk_queue_eviction";

/// `failure_reason` prefix on a conflict attempt abandoned because the
/// revision gate refused to create its revision (the chain root has no PR, is
/// already merged or closed, or no longer exists). The refusal is durable:
/// retrying cannot change it, so the attempt counts toward the churn guard.
pub const REVISION_CREATE_FAILED_REASON: &str = "revision_create_failed";
/// `failure_reason` prefix on a conflict attempt abandoned because creating
/// its revision failed for a reason that can clear on its own (a database
/// error, a failed PR-state probe). No fix was attempted, so such a queue
/// eviction attempt is left out of the churn budget and its `(base, head)`
/// key is released for the retry.
pub const REVISION_CREATE_TRANSIENT_REASON: &str = "revision_create_transient";

/// Sliding window for the orphan-active redispatch churn guard: the
/// 4th orphan-redispatch for a given work item inside one hour is
/// skipped and a warning is logged instead.
pub const ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS: i64 = 60 * 60;
/// Trailing-window terminal-execution count at which the next
/// orphan-redispatch is skipped. The first 3 cycles inside the window
/// go live; the 4th trips the guard.
pub const ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD: i64 = 3;

/// Time-independent half of the orphan-active redispatch churn guard: the
/// number of *consecutive* unproductive terminal executions
/// (`orphaned`/`abandoned`/`failed`/`cancelled`, counted back from the
/// newest and stopped by the first `completed` run) after which the next
/// orphan-redispatch is skipped, **regardless of how long the cycle took**.
///
/// [`ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS`] alone cannot catch a slow
/// loop: a redispatch cycle that takes longer than
/// `WINDOW_SECS / THRESHOLD` ages its own oldest evidence out of the
/// trailing window before the next failure lands inside it, so the count
/// never reaches the threshold no matter how many times the row burns a
/// worker. That is not a tuning problem — a longer window is outrun by a
/// slower loop — so the guard needs a second half that does not reference
/// wall-clock time at all. A 40-50 minute cycle (observed 2026-09-13) sat
/// permanently at two-in-the-window and redispatched indefinitely.
///
/// Deliberately the same strike count as the windowed half: the contract
/// is still "three unproductive runs and the row is parked for a human",
/// with the window only deciding how *fast* churn also trips it. A
/// `completed` execution resets the chain, so a row that works, then later
/// dies once, starts over from zero rather than carrying stale strikes.
pub const ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD: i64 = 3;

/// Which half of the orphan-redispatch churn guard tripped. Carried into
/// the park text so the operator reading the bounced card is told which
/// contract stopped the row, and what will un-stop it — the two halves
/// clear on different events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChurnTrip {
    /// [`ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD`] unproductive terminal
    /// executions inside the trailing
    /// [`ORPHAN_REDISPATCH_CHURN_GUARD_WINDOW_SECS`]: fast churn. Clears on
    /// its own as the window drains.
    Window,
    /// [`ORPHAN_REDISPATCH_CHURN_GUARD_CONSECUTIVE_THRESHOLD`] consecutive
    /// unproductive terminal executions with no successful run in between,
    /// however long they took: slow churn, which no trailing window catches.
    /// Does NOT clear with the passage of time — only a successful run or an
    /// explicit operator start resets it.
    Consecutive,
}

/// `tasks.dispatch_failed_reason` value stamped by
/// [`crate::WorkDb::bounce_churn_guard_parked_to_backlog`] when
/// `boss_engine::orphan_sweep` trips the churn guard on an `active` work item.
/// Distinct from [`crate::CHURN_GUARD_PARKED_ATTENTION_KIND`]: that kind remains
/// in use by `boss_engine::pr_review_recovery` (whose target task stays
/// `in_review`, so it cannot bounce to Backlog), but the `active`-task case
/// now goes through the same `dispatch_failed_reason` representation a
/// pre-spawn dispatch failure uses, so the kanban board reflects the park
/// without ever reading `work_attention_items` — see
/// `docs/designs/dispatch-halt-state-vs-attention-items.md`.
pub const CHURN_GUARD_DISPATCH_FAILED_REASON: &str = "churn_guard";

/// `tasks.dispatch_failed_reason` value stamped by
/// [`crate::WorkDb::bounce_deliberate_park_to_backlog`] when
/// `boss_engine::orphan_sweep` finds an `active` work item whose run ended in a
/// deliberate engine park (`run_done_declared_blocked` / `nudge_breaker_tripped`
/// — see `DELIBERATE_PARK_ATTENTION_KINDS` in that module) with its attention
/// item still open. The board reads the typed halt fields independently
/// of the attention item, so a parked row visibly waits in Backlog (see
/// `docs/designs/dispatch-halt-state-vs-attention-items.md`). This reuses
/// the exact `dispatch_failed_reason` / `dispatch_failed_error` / `dispatch_failed_at`
/// / Backlog-status representation [`CHURN_GUARD_DISPATCH_FAILED_REASON`]
/// established, under its own reason, for one deliberate purpose: a park is a
/// human decision, not a transient dispatch failure, so
/// `boss_engine::dispatch_failure_recovery_sweep` must NEVER treat a row carrying
/// this reason as eligible for its own automatic retry the way it does for
/// [`CHURN_GUARD_DISPATCH_FAILED_REASON`] — only an explicit `bossctl work
/// start` (or kanban drag-to-Doing) may clear a deliberate park, exactly the
/// contract the attention item it is layered over already carries.
///
/// A row can be *both* deliberately parked and churn-tripped at once (the
/// worker declared itself blocked after several unproductive runs). This
/// reason wins over [`CHURN_GUARD_DISPATCH_FAILED_REASON`] in that case —
/// see `bounce_deliberate_park_to_backlog`'s `churn_context` parameter — since
/// the park is the stronger, human-only-clearable condition; the churn detail
/// is folded into the body text instead so the card names both.
pub const DELIBERATE_PARK_DISPATCH_FAILED_REASON: &str = "deliberate_park";

/// `tasks.dispatch_failed_reason` value stamped when the execution that
/// governed a work item was **cancelled** — by a person (`bossctl executions
/// cancel`, `bossctl agents stop`, a kanban drag back to Backlog, the app's
/// cancel action), the coordinator, or an engine lifecycle transition that
/// deliberately stopped it. A cancel means "stop until asked", so the row is
/// moved to Backlog with `autostart = 0` in the same transaction and will not
/// restart on its own; `dispatch_failed_error` records who cancelled it
/// ([`StatusActor`]) and why, and `dispatch_failed_at` when. The same cancel
/// is recorded durably (`cancel_records`), from where the engine writes it to
/// `engine-audit.log` and the execution's dispatch timeline. Like
/// [`DELIBERATE_PARK_DISPATCH_FAILED_REASON`] this is not a dispatch failure:
/// the dispatch-failure recovery sweep must never retry it. Only an explicit
/// `bossctl work start` (or kanban drag-to-Doing) resumes the row, which also
/// clears the stamp when the fresh run starts.
///
/// This is a different mechanism from parking (`parking.rs`): a parked row
/// leaves the default board until someone un-parks it, and a park's own
/// cancels opt out of this stamp. A stopped row stays in Backlog, visibly.
///
/// Without it, cancelling a queued card's execution leaves the card `todo`
/// with `autostart = 1` behind a run that ended, which the engine never
/// replaces by itself: the card reads as queued while nothing will start.
pub const EXECUTION_CANCELLED_DISPATCH_FAILED_REASON: &str = "execution_cancelled";

/// One-line CLI headline for a `tasks.dispatch_failed_reason` value.
/// A deliberate park is a wait, not a failure, and a cancel is a stop, so
/// neither may share the "Dispatch failed" prefix every other reason uses.
/// `print_task_details` (`cli/src/output.rs`) and `bossctl agents status`
/// (`bossctl/src/agents.rs`) both print this, so a further reason added
/// later cannot regress the same "failed" mislabel. Mirrors
/// `WorkDispatchFailureBanner.headline` on the kanban card (colon here, em
/// dash there).
pub fn dispatch_halt_headline(reason: &str) -> String {
    if reason == DELIBERATE_PARK_DISPATCH_FAILED_REASON {
        "Waiting on you: deliberate park".to_owned()
    } else if reason == EXECUTION_CANCELLED_DISPATCH_FAILED_REASON {
        "Stopped: execution cancelled".to_owned()
    } else {
        format!("Dispatch failed: {reason}")
    }
}

/// Verbatim substring [`crate::WorkDb::deliberate_park_text`] writes into the
/// `dispatch_failed_error` body when a deliberately parked row has ALSO
/// tripped the churn guard. `tools/boss/app-macos/Sources/WorkBoardBanners.swift`
/// (`WorkDispatchFailureBanner.reasonLabel`) matches on this exact string to
/// decide whether to render the combined "deliberate park + churn guard"
/// headline instead of the plain park one — see the `/// Mirrors` comment
/// there. The unit test `combined_park_churn_marker_matches_swift_banner`
/// `include_str!`s that Swift file and asserts this constant appears in it,
/// so a wording change on either side fails the test instead of silently
/// dropping the churn half of the card headline. The bounce-path assertion
/// that the generated body *contains* this constant only proves the churn
/// branch ran; it does not pin the value.
pub const DELIBERATE_PARK_CHURN_COMBINED_MARKER: &str = "tripping the churn guard on top of the park";

#[cfg(test)]
mod combined_park_churn_marker_pin {
    /// Byte-identity pin: `WorkDispatchFailureBanner.combinedParkChurnMarker`
    /// in the live Swift source must contain this crate's
    /// [`super::DELIBERATE_PARK_CHURN_COMBINED_MARKER`] verbatim. A bounce-path
    /// `contains(CONSTANT)` check cannot do this job — that body is produced
    /// by interpolating the same constant, so expected and actual move
    /// together. Reading the Swift file is the same pattern
    /// `boss_construct_scan` uses for `CHECKS.yaml`.
    #[test]
    fn combined_park_churn_marker_matches_swift_banner() {
        let swift = include_str!(env!("BOSS_WORK_BOARD_BANNERS_SWIFT"));
        assert!(
            swift.contains(super::DELIBERATE_PARK_CHURN_COMBINED_MARKER),
            "WorkBoardBanners.swift must contain DELIBERATE_PARK_CHURN_COMBINED_MARKER \
             verbatim so reasonLabel can match the engine body; changing the Rust \
             constant without the Swift literal (or vice versa) silently drops the \
             churn half of the card headline"
        );
    }
}

#[cfg(test)]
mod dispatch_halt_headline_tests {
    #[test]
    fn does_not_label_a_park_as_failed() {
        assert_eq!(
            super::dispatch_halt_headline(super::DELIBERATE_PARK_DISPATCH_FAILED_REASON),
            "Waiting on you: deliberate park",
        );
        assert_eq!(
            super::dispatch_halt_headline(super::EXECUTION_CANCELLED_DISPATCH_FAILED_REASON),
            "Stopped: execution cancelled",
        );
        assert_eq!(
            super::dispatch_halt_headline(super::CHURN_GUARD_DISPATCH_FAILED_REASON),
            "Dispatch failed: churn_guard",
        );
        assert_eq!(
            super::dispatch_halt_headline("spawn_timeout"),
            "Dispatch failed: spawn_timeout",
        );
    }
}

/// Outcome of [`crate::WorkDb::classify_dispatch_stall`] — whether a persistently
/// stalled execution the escalation sweep detected should actually be
/// escalated onto the work-item attention surface, and if not, why.
///
/// The sweep's detector (`boss_engine::dispatch_reader::persistently_stalled`)
/// is a pure scan of the per-execution `dispatch.jsonl` mirrors with no
/// view of the DB — deliberately, so it still works when the engine RPC is
/// wedged. That blind spot is exactly why it over-reports: a mirror can
/// outlive its execution row, describe an already-terminal execution, or
/// belong to an execution whose `work_item_id` is not a product/project/task
/// at all. An `automation_triage` execution carries the `automations.id`
/// (an `auto_…` id) as its `work_item_id`
/// (`WorkDb::create_automation_triage_execution`), and
/// [`crate::WorkDb::file_dispatch_stage_stalled_attention`] cannot
/// target that — `product_id_for_work_item` rejects the id with
/// `unknown work item id format: auto_…`. Only [`Self::Escalate`] is safe to
/// file; the other variants are the sweep's cue to skip (and count) the
/// stall rather than hammer the trace with a per-item failure every 60s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallEscalation {
    /// The execution is live (non-terminal) and bound to a real work item.
    /// Carries the row's authoritative `work_item_id` to file/refresh the
    /// attention item against.
    Escalate { work_item_id: String },
    /// The execution's `work_item_id` is not a product/project/task — e.g.
    /// an `automation_triage` execution whose id is an `auto_…` automation
    /// id. Such executions have no kanban card to surface a stall on; their
    /// stalls remain visible via the `stage_stalled` dispatch event and
    /// `bossctl dispatch ghost-active --include-stalled`.
    NotWorkItem,
    /// The execution row is already terminal
    /// (`completed`/`failed`/`abandoned`/`cancelled`/`orphaned`) — a dead
    /// timeline whose mirror simply stopped, not a live stall.
    Terminal,
    /// No execution row exists for the mirror's id — retention-swept, or an
    /// on-disk mirror that outlived its DB row. Nothing live to escalate.
    Missing,
}

/// Cooldown after a pre-spawn dispatch failure exhausts
/// `PRE_START_RETRY_DELAYS` and `bounce_dispatch_failed_to_backlog` parks
/// the work item in Backlog (`autostart = 0`, `dispatch_failed_reason`
/// set) before `boss_engine::dispatch_failure_recovery_sweep` gives it
/// another shot. Long relative to the ~65s in-process retry window —
/// the point of the bounce was to stop hammering a broken host/repo
/// immediately, so the recovery sweep's cadence is "try again later, in
/// case the world changed," not a tighter retry.
pub const DISPATCH_FAILURE_RECOVERY_MIN_AGE_SECS: i64 = 10 * 60;
/// Sliding window for the dispatch-failure-recovery churn guard: once a
/// work item has produced this many terminal executions inside the
/// window, the recovery sweep stops re-enqueueing it and leaves it
/// parked for a human. The attention item `record_pre_start_failure`
/// raised at the original bounce is the escalation; the sweep does not
/// raise a second one on every skip.
pub const DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_WINDOW_SECS: i64 = 24 * 60 * 60;
/// Trailing-window terminal-execution count at which the recovery sweep
/// stops auto-re-enqueueing a work item.
pub const DISPATCH_FAILURE_RECOVERY_CHURN_GUARD_THRESHOLD: i64 = 5;

/// Sliding window for the duplicate-create guard: a non-deleted task/chore
/// in the same product with the same name created within this many seconds
/// of the attempted insert causes a `DuplicateTaskError` unless
/// `force_duplicate` is set on the input.
pub const DUPLICATE_GUARD_WINDOW_SECS: i64 = 60;

/// Phase 12 #40 — sliding window for the CI-retry churn guard. The
/// engine counts `ci_remediations` created in the last
/// `CI_CHURN_WINDOW_SECS` for the work item; once the count crosses
/// [`CI_CHURN_LIMIT`], the next manual `boss engine ci retry`
/// invocation is rate-limited and requires `--force` to proceed.
pub const CI_CHURN_WINDOW_SECS: i64 = 60 * 60;
/// Threshold for [`CI_CHURN_WINDOW_SECS`]. Set well above the default
/// 3-attempt budget so the natural failure → fix → green cycle never
/// triggers; the only realistic path to 5 within an hour is repeated
/// manual retries against a flaky / fundamentally-broken PR.
pub const CI_CHURN_LIMIT: i64 = 5;
