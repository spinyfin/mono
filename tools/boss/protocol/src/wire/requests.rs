//! Requests sent by clients to the engine, alphabetically through QueryExecutions.
//! The remaining variants live in `requests_tail.rs`; the macro joins one enum
//! so Rust exhaustiveness checks and the serialized request shape stay intact.

use super::*;

#[path = "requests_tail.rs"]
mod requests_tail;
use requests_tail::remaining_requests;

remaining_requests! {

    /// Manually abandon a non-terminal conflict attempt with the supplied
    /// reason (PR closed, parent merged externally, or manual override).
    /// Unlike worker-facing `mark-failed`, this records an explicit decision
    /// to step away. Already-terminal attempts yield a WorkError.
    AbandonConflictResolution {
        attempt_id: String,
        reason: String,
    },

    /// Register a new remote SSH host. The engine stores the row, then
    /// pushes the `boss-remote-run` wrapper, verifies `cube` is invocable
    /// over non-interactive SSH, and runs capability discovery against the
    /// host — the same `host_provisioning` sequence `bossctl hosts add`
    /// drives. Discovered capabilities are persisted with `source =
    /// "auto"`. On success replies with [`FrontendEvent::HostResult`]. On
    /// failure replies with [`FrontendEvent::Error`] with a human-readable
    /// message. The host row is created before provisioning; if any step
    /// fails the host is left disabled (same policy as the CLI).
    AddHost {
        id: String,
        ssh_target: String,
        #[serde(default = "serde_defaults::default_pool_size")]
        pool_size: i64,
        #[serde(default)]
        tags: Vec<String>,
    },

    /// Add one user-defined capability tag to a registered host.
    /// Replies with [`FrontendEvent::HostUpdated`] on success.
    AddHostTag {
        host_id: String,
        tag: String,
    },

    /// Cancel a non-terminal execution. Marks the execution row
    /// `cancelled`, releases any cube workspace lease it still holds,
    /// and performs a token-verified teardown of the run's tmux session
    /// (if one was allocated), detaching any app viewer.
    /// Already-terminal rows return `WorkError` (not a silent no-op).
    ///
    /// When `queued_only` is true (used by `bossctl executions cancel`),
    /// only never-started rows (`queued` / `ready` / `waiting_dependency`)
    /// are accepted. Live or mid-flight rows are refused with a message
    /// that points at `bossctl agents stop` (or `work cancel` for the
    /// broader non-terminal case). The caller-supplied `reason` is recorded
    /// in the engine audit trail and the terminalization log line so the
    /// cancellation is distinct from `orphaned` (engine lost the run) and
    /// `abandoned`.
    CancelExecution {
        execution_id: String,
        /// Caller-supplied reason for the audit trail. Optional; when
        /// absent the engine records a default of `explicit cancel`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Restrict cancellation to never-started executions. Used by
        /// `bossctl executions cancel`; `bossctl work cancel` leaves this
        /// false so it can still tear down a running row.
        #[serde(default)]
        queued_only: bool,
    },

    /// App-only coordinator chat: send a message, cancel the in-flight turn,
    /// answer a permission request, or fetch items after a sequence number.
    /// The operation sits flat beside `type` under `op`; see
    /// [`CoordinatorChatOperation`]. Replies with
    /// [`FrontendEvent::CoordinatorChatResult`].
    CoordinatorChat {
        #[serde(flatten)]
        operation: CoordinatorChatOperation,
    },

    CreateExecution {
        #[serde(flatten)]
        input: CreateExecutionInput,
    },

    CreateRun {
        #[serde(flatten)]
        input: CreateRunInput,
    },

    /// App's reply to a previous `FrontendEvent::EngineRequest`.
    /// `request_id` echoes the value the engine sent.
    EngineResponse {
        request_id: String,
        response: EngineToAppResponse,
    },

    /// Read-only: answer "would this work item dispatch right now, and if
    /// not, why not?" — the current dispatch-pause snapshot plus every
    /// other non-overridable blocker (interactive concurrency cap, unmet
    /// dependencies, churn-guard parking, `autostart: false`, ineligible
    /// status), computed by the exact same function the mutating
    /// `RequestExecution { bypass_dispatch_pause: true, .. }` path
    /// consults. No DB writes; no topic events. The macOS app calls this
    /// before a drag-to-Doing that would request execution, so it can
    /// render a pause-only confirmation (or bounce the card back when a
    /// non-overridable blocker is present) without reproducing engine
    /// admission rules client-side. Replies with
    /// [`FrontendEvent::DispatchAdmissionEvaluated`]. See
    /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
    EvaluateDispatchAdmission {
        work_item_id: String,
    },

    /// Boss-tier RPC: bring the worker pane hosting `run_id` to the
    /// front in the macOS app. Resolves `run_id → slot_id` via the
    /// engine's worker registry and forwards a `FocusWorkerPane`
    /// engine→app request. Used by `bossctl agents focus`. Returns a
    /// `WorkError` if the run is unknown or has no allocated pane.
    FocusWorkerPane {
        run_id: String,
    },

    /// Generate a guide for an existing PR, capturing sources if needed.
    /// Resolves revisions to their chain root and requires a PR and repository.
    /// Works for open, merged, and closed PRs regardless of automatic rollout
    /// flags. Reuses a live attempt or an already used idempotency token;
    /// otherwise admits a new epoch and immutable version, preserving history.
    /// Replies with [`FrontendEvent::ReviewGuideRetryQueued`],
    /// [`FrontendEvent::ReviewGuideGenerationRefused`] when the work item is
    /// not eligible for a guide (design/investigation deliverable), or
    /// [`FrontendEvent::WorkError`] for an operational failure.
    GenerateReviewGuide {
        root_task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_token: Option<String>,
        /// True when the app asked because a person opened the guide.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        on_open: bool,
    },

    /// Read the stored coordinator session handoff (see
    /// [`CoordinatorHandoffView`]), or `None` when no coordinator session
    /// has ever written one. Backs `boss handoff show`. Replies with
    /// [`FrontendEvent::CoordinatorHandoffResult`]; a stored handoff that
    /// cannot be decoded is a [`FrontendEvent::WorkError`], never an empty
    /// success — "nothing stored" and "stored but unreadable" are
    /// different states and the caller must be able to tell them apart.
    GetCoordinatorHandoff {
        /// Explicitly request credential recovery through the main session inbox.
        #[serde(default)]
        redeliver: bool,
    },

    /// Worker → engine: the caller's own PR's CI checks from the shared
    /// merge-poller observation, never a per-worker GitHub fetch.
    ///
    /// Attribution matches [`Self::GetWorkerContext`] exactly.
    ///
    /// `wait: false` (the default) is a snapshot: missing, stale, or
    /// incomplete data fails explicitly with
    /// [`FrontendEvent::PrChecksResult`] `outcome = no_data` (or `error` /
    /// `no_pr`). `wait: true` holds until CI settles for the announced
    /// head, the timeout elapses, or the observation is cancelled.
    /// `timeout_secs` bounds a wait (default 2 hours, engine-capped);
    /// supplying it without `wait` is treated as a wait.
    ///
    /// Replies with [`FrontendEvent::PrChecksResult`], or
    /// [`FrontendEvent::ProposalRejected`] when attribution fails.
    GetPrChecks {
        run_id: String,
        #[serde(default)]
        wait: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
        /// The pushed head of the caller's workspace. Used, for this request
        /// only, when the engine has not observed a publication for the PR:
        /// some drivers do not report command output, and an engine restart
        /// forgets announcements. Never replaces an announced head.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pushed_head: Option<String>,
    },

    /// Worker → engine, read-only: the caller's own PR's mergeability as
    /// Boss last observed it — `mergeable`, `merge_state_status`,
    /// `head_sha`, and `observed_at`, sourced from the merge poller's
    /// stored state, never a live GitHub call by default.
    ///
    /// Attribution matches [`Self::GetWorkerContext`] exactly.
    ///
    /// `refresh: true` requests a single, bounded, on-demand `gh pr view`
    /// probe instead of the stored snapshot — for the case where the
    /// caller just pushed and needs current state. The refresh is
    /// engine-wide rate-limited: if the budget is exhausted, the stored
    /// snapshot is returned instead with `refresh_throttled: true`, never
    /// blocked or errored. `refresh: false` (the default) never issues a
    /// GitHub call.
    ///
    /// Replies with [`FrontendEvent::PrStatusResult`], or
    /// [`FrontendEvent::ProposalRejected`] when attribution fails.
    GetPrStatus {
        run_id: String,
        #[serde(default)]
        refresh: bool,
    },

    /// Boss-tier RPC: place an explicit hold on the live run
    /// `run_id`, exempting it from the idle-park
    /// ([`crate::LiveWorkerState`]'s owning
    /// `WorkerCompletionHandler::nudge_or_park`) and auto-reap
    /// (`stale_worker_sweep`) sweeps until released
    /// ([`Self::ReleaseHoldRun`]) or the run ends. `reason` is an
    /// optional free-text note surfaced on `agents list`/`agents status`.
    /// Does NOT protect the run from a direct `bossctl agents stop` /
    /// `agents reap` — those break-glass verbs still work on a held run.
    /// Used by `bossctl agents hold`. Replies with
    /// [`FrontendEvent::RunHeld`], or `WorkError` if `run_id` is not a
    /// live run.
    HoldRun {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },

    /// Boss-tier RPC: interrupt the worker pane hosting `run_id` —
    /// equivalent to the human pressing Esc inside that pane.
    /// Resolves `run_id → slot_id` and delivers Esc through tmux.
    /// Cancels the worker's in-flight turn without killing the run.
    /// Used by `bossctl agents interrupt`. Returns a `WorkError` if
    /// the run is unknown or has no tmux-hosted pane.
    InterruptWorkerPane {
        run_id: String,
    },

    /// Read-only query: every slot the app currently hosts a session in,
    /// classified against the engine's live registry AND its durable
    /// state — live, "engine lost track of it but durable state still
    /// corroborates a running process" (`LiveProcessNoRegistry`),
    /// "durable status says a worker should exist; no live-state entry"
    /// (`DurableOccupantNoRegistry`), occupancy that live tmux could not
    /// corroborate (`OccupancyInconclusive`), or a true husk. Powers
    /// `bossctl agents list --all` and worker-reference
    /// resolution (crew name / slot id / run id) for every `agents` verb,
    /// both of which are otherwise structurally blind to a pane the live
    /// registry has dropped — `ListWorkerLiveStates` only reflects the
    /// engine's own `LiveWorkerStateRegistry`, which by definition has no
    /// entry for one. Replies with
    /// [`FrontendEvent::HostedPaneStatusList`]; an empty list (not an
    /// error) when no app session is registered or the app hosts
    /// nothing.
    ListHostedPaneStatuses,

    /// Read tmux's current session evidence for every live worker. This is
    /// intentionally on-demand rather than part of the hook-driven live-state
    /// push, because every response shells out to tmux.
    /// Replies with [`FrontendEvent::TmuxWorkerStatusesList`].
    ListTmuxWorkerStatuses,

    /// Snapshot of every allocated worker slot's live state — what
    /// model it's running, what activity (working / waiting / idle /
    /// errored / terminated), most recent tool, etc. Source of truth
    /// for the kanban Doing-icon and the per-pane titlebar pill.
    /// Subscribers can also listen on the `worker.live_states` topic
    /// for push updates whenever any slot's state changes.
    ListWorkerLiveStates,

    /// Worker-facing escape hatch for the merge-conflict resolution
    /// flow: flip a `conflict_resolutions` attempt to `failed` with a
    /// reason. The CLI surface is `boss engine conflicts mark-failed
    /// <attempt-id> --reason <r>` — workers call it when they hit one
    /// of the stop conditions (semantic obsolescence, product decision
    /// required, architectural mismatch) and decide not to push. `reason`
    /// must be one of [`crate::CONFLICT_MARK_FAILED_REASONS`]; any other
    /// string is rejected. See
    /// `tools/boss/docs/designs/merge-conflict-handling-in-review.md`
    /// Q4 / Q11.
    MarkConflictResolutionFailed {
        attempt_id: String,
        reason: String,
        /// Required (and validated) when `reason` is
        /// `architectural_mismatch`; ignored for every other reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<crate::ArchitecturalMismatchEvidence>,
    },

    /// User-initiated "Merge When Ready" for a Review-lane task's PR.
    /// The engine resolves the task's PR and its product's merge
    /// mechanism, then fires the appropriate operation:
    /// - `direct` (default; also covers a GitHub-native merge queue):
    ///   - repo has a merge queue → enqueue the PR
    ///   - no merge queue, checks passing → merge directly
    ///   - no merge queue, checks pending → enable auto-merge
    /// - `trunk_queue`: submit the PR to the product's Trunk merge queue
    ///   (`POST submitPullRequest`) and record a standing merge intent the
    ///   queue poller tracks to a terminal state. A missing/rejected Trunk
    ///   API token surfaces as a loud [`FrontendEvent::WorkError`] — never
    ///   a silent fallback to the `direct` verb. A second click while an
    ///   intent is already active is a no-op that re-reports success
    ///   without re-submitting.
    ///
    /// Pre-flight guards: the task must be a task/chore (not a project),
    /// have `status == "in_review"`, and carry a non-empty `pr_url`.
    /// Any failure returns [`FrontendEvent::WorkError`]. On success,
    /// replies with [`FrontendEvent::MergeWhenReadyAccepted`] and kicks
    /// the PR-reconciler so the kanban reflects the new state promptly.
    MergeWhenReady {
        work_item_id: String,
        /// Revisions explicitly acknowledged by the human. New revisions
        /// or changed statuses require another confirmation.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        confirmed_revisions: Vec<crate::OpenMergeRevision>,
        /// Design plan the person reviewed when they clicked Merge, when known.
        /// JSON that omits the key deserializes as `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        design_plan_consent: Option<crate::DesignPlanMergeConsent>,
    },

    /// Boss-tier RPC: ask the macOS app to open `path` (an absolute or
    /// caller-cwd-relative markdown file, resolved to absolute by the
    /// `bossctl open` caller before it reaches the wire) in the same
    /// in-app renderer window File ▸ Open uses. The engine — not the
    /// app — validates that the path exists, is readable, and has a
    /// markdown extension, so the SwiftUI layer stays a thin reader.
    /// Opening the same path twice focuses the existing renderer
    /// window rather than opening a duplicate (the window is keyed by
    /// its content, which is identical for a repeat open). Replies
    /// with [`FrontendEvent::DocumentOpened`] on success or
    /// [`FrontendEvent::WorkError`] on failure (path not found, not
    /// readable, not markdown, or no app session registered).
    OpenDocument {
        path: String,
    },

    /// App asks the engine for a terminal into the workspace of a work
    /// item's already-live execution (Doing-column debugging affordance).
    /// Unlike [`Self::OpenReviewTerminal`], this does NOT lease a new
    /// workspace — it reads the `workspace_path` already held by the
    /// running worker's execution row, so the terminal opens alongside
    /// the worker without disturbing its session. The engine replies with
    /// [`FrontendEvent::LiveWorkspaceTerminalReady`] on success or
    /// [`FrontendEvent::WorkError`] if the work item has no live
    /// execution / leased workspace.
    OpenLiveWorkspaceTerminal {
        work_item_id: String,
    },

    /// App asks the engine to lease a workspace for the given Review-
    /// column work item, fetch the PR branch, and create a fresh jj
    /// commit off `<branch>@origin`. The engine replies with
    /// [`FrontendEvent::ReviewTerminalReady`] on success or
    /// [`FrontendEvent::WorkError`] on failure.
    OpenReviewTerminal {
        work_item_id: String,
    },

    /// Boss-tier RPC: queue a probe prompt for `run_id` and deliver it at the
    /// earliest opportunity the worker's pane actually offers.
    ///
    /// Transport follows the worker's pane posture, not the caller: if the
    /// pane will take a write — parked at its prompt, or mid-turn on a driver
    /// that buffers pane input, as Claude Code does — the engine writes the
    /// text during this call and the agent takes it as a prompt without
    /// needing a boundary. Only a pane that cannot be written to holds the
    /// text for the next `PostToolUse` boundary and then the next `Stop`.
    /// Waiting for a `Stop` was the old default, and for a worker in a long
    /// autonomous run that is effectively its terminal one — so a probe meant
    /// to steer arrived after the work it was meant to redirect.
    ///
    /// The engine evaluates deliverability **before** accepting, and answers
    /// with exactly one of two events. On acceptance,
    /// [`FrontendEvent::ProbeQueued`] carries the engine-minted `probe_id`
    /// and the [`crate::ProbeDeliveryExpectation`] the engine believes it can
    /// keep. When the probe cannot be delivered at all — no live pane for the
    /// run, or a terminal worker — it answers
    /// [`FrontendEvent::ProbeRefused`] and queues nothing. Accepting a probe
    /// that will never arrive is the failure mode this split exists to
    /// prevent: the caller could not distinguish it from "arriving shortly".
    ///
    /// One probe is delivered per reply cycle: while a probe is in flight
    /// (written, reply not yet emitted) the rest of the run's queue waits, so
    /// several probes arrive in order rather than piling into the composer at
    /// once. A chore-update notice is written on a separate path and is not
    /// serialized against probes — the agent consumes whichever text reached
    /// its composer first, exactly as it would for a human typing.
    ///
    /// The worker's reply is surfaced asynchronously via
    /// [`FrontendEvent::ProbeReplied`] on the [`probe_topic`] for
    /// `run_id`, and delivery progress can be polled with
    /// [`FrontendRequest::ProbeStatus`]. Mid-turn probes are prefixed with
    /// `[nudge]` in the transcript so the worker and human
    /// readers can identify coordinator-injected text.
    ProbeRun {
        run_id: String,
        text: String,
        /// Queue **priority**, not transport: when `true` the probe is pushed
        /// to the front of the run's queue so it lands before any probe
        /// already waiting there. It does not select a delivery boundary —
        /// the engine picks the earliest one the pane allows either way — and
        /// it is not a precondition for mid-turn delivery.
        #[serde(default)]
        urgent: bool,
        /// Interrupt the worker's in-flight turn so the text lands **now**,
        /// rather than waiting for a boundary the worker may never reach.
        ///
        /// Defaults to `true`, including for a payload from a client too old
        /// to send the field, because that is the behaviour the common case
        /// needs: a probe exists to redirect a worker that is *currently*
        /// going the wrong way, and the boundary a non-interrupting probe
        /// waits for is — for an autonomous run that ends by opening its PR —
        /// the run's last. Waiting for it means the text is read by nobody.
        ///
        /// When `true` the engine answers [`FrontendEvent::ProbeDelivered`]
        /// with the *settled* delivery state: the call blocks for the
        /// driver's declared interrupt budget plus the injection's
        /// verification window, so the caller is told what actually happened
        /// instead of what was accepted. When `false` the engine queues the
        /// probe and answers [`FrontendEvent::ProbeQueued`] exactly as before.
        ///
        /// Setting this to `false` is a real choice with a real cost on the
        /// other side: interrupting aborts whatever the worker was doing —
        /// possibly a partial edit or an in-flight build — so a probe that
        /// genuinely can wait for a boundary should say so and let the
        /// worker finish.
        #[serde(default = "serde_defaults::default_probe_interrupt")]
        interrupt: bool,
    },

    /// Boss-tier RPC: read the current delivery state of one probe, by the
    /// `probe_id` a prior [`FrontendRequest::ProbeRun`] returned.
    ///
    /// Answers [`FrontendEvent::ProbeStatusResult`], or [`FrontendEvent::WorkError`]
    /// when the id is unknown to this engine process (probe ids are minted per
    /// process and are not persisted). This is the queryable half of honest probe
    /// reporting: acceptance says where the engine intends to deliver, this says
    /// how far it actually got.
    ProbeStatus {
        probe_id: String,
    },

}
