//! Remaining request variants, alphabetically from ReadCiJobLog.

macro_rules! remaining_requests {
    ($($first:tt)*) => {
        crate::rpc::rpc_requests! {
            $($first)*

            /// Boss-only RPC: mark the execution backing `run_id` as the
            /// terminal `orphaned` status and preserve its cube workspace
            /// lease so a fresh execution can resume against the same branch.
            /// Used by `bossctl agents reap` for orphans that the engine
            /// startup heuristics missed — e.g. when the cube lease is still
            /// within its TTL because the previous app crash was recent.
            /// Returns `WorkError` if the run id is unknown or already
            /// terminal.
            ReapRun {
                run_id: String,
            },

            /// Re-fetch the bound pull request's check, mergeability, and merge-queue
            /// state from GitHub and return a fresh runtime card patch for the chain.
            /// Replies with [`FrontendEvent::WorkRuntimePatch`] or
            /// [`FrontendEvent::WorkError`].
            RecheckPrChecks {
                work_item_id: String,
            },

            /// Re-evaluate current pane/driver liveness and return a fresh worker snapshot.
            RecheckWorkerLiveness {
                run_id: String,
            },

            /// Worker-facing telemetry closes the producer-side blind spot in
            /// `conflict_resolutions`: a normal (non-conflict-resolution) worker's
            /// `cube workspace rebase` reported `REBASED_WITH_CONFLICTS` mid-task,
            /// resolved inline and never surfaced to `conflict_watch`. The CLI
            /// surface is `boss engine conflicts record-producer`. The engine
            /// resolves `product_id` / `work_item_id` / any existing `pr_url`
            /// from `execution_id`; the row is inserted already terminal
            /// (`status = 'succeeded'`, `event_source = 'producer_rebase'`) —
            /// by the time a worker calls this it has already resolved the
            /// conflict, so there is no separate pending/running lifecycle to
            /// track. Replies with [`FrontendEvent::ConflictResolution`].
            ///
            /// `deterministic_resolvers` maps each conflicted file to the resolver
            /// class that resolved it, when `boss engine conflicts resolve-rebase`
            /// resolved the conflict mechanically; the row is then recorded at the
            /// deterministic rung. Empty when the worker resolved it by hand.
            RecordProducerSideConflict {
                execution_id: String,
                head_branch: String,
                base_branch: String,
                conflicted_files: Vec<String>,
                #[serde(default, skip_serializing_if = "HashMap::is_empty")]
                deterministic_resolvers: HashMap<String, String>,
            },

            /// App-only acknowledgement of a destructive coordinator recreate — either
            /// the model-mismatch prompt or a manually initiated reset. The expected
            /// token prevents a delayed confirmation from destroying a coordinator
            /// that recovery (or another confirmed recreate) has already replaced.
            RecreateCoordinator {
                expected_spawn_token: String,
                #[serde(default)]
                reason: CoordinatorRecreateReason,
                /// Explicit override when no fresh handoff is available.
                #[serde(default)]
                force_without_handoff: bool,
            },

            /// App self-identifies as the singleton app session. The engine
            /// rejects this unless `LOCAL_PEERPID` matches the app's pid (the
            /// engine's parent). After registration, `EngineRequest` events
            /// flow to this session only.
            RegisterAppSession,

            /// Boss-tier RPC: release a previously-placed [`Self::HoldRun`] hold
            /// on `run_id`, restoring the idle-park/auto-reap sweeps' normal
            /// behavior for it. Idempotent — releasing a run with no hold in
            /// place still replies `RunHoldReleased`. Used by `bossctl agents
            /// release-hold`. Replies with [`FrontendEvent::RunHoldReleased`].
            ReleaseHoldRun {
                run_id: String,
            },

            /// App notifies the engine that a review terminal window has closed
            /// and the associated workspace lease should be released. This is
            /// fire-and-forget: the engine logs failures but does not reply.
            ReleaseReviewTerminal {
                lease_id: String,
            },

            /// Deregister a remote host. Fails for the built-in `local` host
            /// (matching the `bossctl hosts remove` invariant). Replies with
            /// [`FrontendEvent::HostRemoved`] on success or
            /// [`FrontendEvent::Error`] on failure.
            RemoveHost {
                id: String,
            },

            /// Remove one user-defined capability tag from a host. Only user
            /// tags can be removed; auto-discovered tags are managed by the
            /// engine heartbeat. Replies with [`FrontendEvent::HostUpdated`].
            RemoveHostTag {
                host_id: String,
                tag: String,
            },

            /// App-only: report whether the coordinator chat composer currently has an
            /// unsent draft (`true`) or is empty (`false`). The engine holds this in
            /// memory for the lifetime of the registered app session and clears it to
            /// `None` when the app disconnects or re-registers; idle auto-upgrade only
            /// treats the coordinator as idle when `Some(false)` was explicitly
            /// reported. Fire-and-forget.
            ReportCoordinatorDraftState {
                has_draft: bool,
            },

            RequestExecution {
                #[serde(flatten)]
                input: RequestExecutionInput,
            },

            /// App → engine: the Agents view is showing a live local worker it has
            /// no viewer (terminal pane) for, and asks the engine to send
            /// `AttachWorkerPane` for that run again. Sent when the view (or the
            /// page holding the worker) becomes visible, never on a timer — the
            /// engine's own bounded retry covers a failed attach while the user is
            /// not looking. Idempotent: an attach for a run the app already hosts
            /// succeeds without creating a second viewer. Fire-and-forget; the
            /// outcome arrives as `AttachWorkerPane` (or as
            /// `LiveWorkerState::viewer_attach_error` on the live-state topic).
            RequestWorkerPaneAttach {
                run_id: String,
            },

            /// App → engine, read-only: resolve the human label (work item short id
            /// and title, PR, and what the run was for) of each listed execution
            /// from the durable execution → work item → PR binding. The Agents view
            /// sends the ids of runs the engine has released, whose live-worker
            /// state is gone, so a finished pane keeps naming its work item. Replies
            /// with [`FrontendEvent::ExecutionLabelsResolved`] carrying one label per
            /// requested id (a deleted work item or unknown execution is a label
            /// with that status, never an error). No DB writes; no topic events.
            ResolveExecutionLabels {
                execution_ids: Vec<String>,
            },

            /// Boss-only break-glass RPC: instruct the app to tear down
            /// whatever pane is hosted in `slot_id` and free the slot in the
            /// app's own bookkeeping — WITHOUT resolving through a run id.
            /// Exists for "husk" panes: a pane the app still hosts but the
            /// engine has no live-tracked run for (crash, terminal-fail path
            /// bug, spawn-ack timeout). `bossctl agents retire-pane` resolves a
            /// crew name or run id to `slot_id` client-side (durable-state
            /// resolution, same as every other `agents` verb); the wire request
            /// itself stays slot-keyed since that is what actually identifies a
            /// pane to the app.
            ///
            /// Refuses with `WorkError` when the engine's own
            /// `LiveWorkerStateRegistry` still shows a live (non-terminal) run
            /// in `slot_id`, or shows a terminal entry contradicted by real
            /// recent hook/tool activity — either way that pane is not safe to
            /// tear down blind, and the caller must use `agents stop` instead.
            /// When the registry has no entry at all but durable state
            /// corroborates a still-running process for an inferred-terminal
            /// execution (the shape a worker the engine lost track of takes),
            /// this no longer refuses: it performs the same durable-state
            /// teardown `agents stop` uses, then completes the retirement.
            /// Idempotent otherwise: a slot the app doesn't recognise (already
            /// released, never allocated) still replies `PaneRetired`.
            RetirePane {
                slot_id: u8,
            },

            /// Reset a terminal-failure attempt back to `pending` so the
            /// dispatcher re-spawns a worker. Valid for rows whose status
            /// is `failed` or `abandoned`; calling on a non-terminal row
            /// (`pending` / `running`) is rejected. The parent work item is
            /// re-flipped to `blocked: merge_conflict` and the new
            /// `blocked_attempt_id` points at the reset row.
            ///
            /// Also valid for a `deferred` row, where it means "resolve this
            /// conflict now": the deferral ends as `human_request`, the parent
            /// stays in review, and the conflict watcher starts the resolution on
            /// its next pass. The reply carries the ended deferral row.
            RetryConflictResolution {
                attempt_id: String,
            },

            /// Retry generation from an already selected comparison. Unlike
            /// `GenerateReviewGuide`, this explicitly replaces a live attempt.
            /// Replaying an idempotency token returns its original attempt. Replies
            /// with `ReviewGuideRetryQueued`, or `WorkError` if no comparison exists.
            RetryReviewGuide {
                root_task_id: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                idempotency_token: Option<String>,
            },

            /// Boss-tier RPC: write `text` into the worker pane hosting
            /// `run_id` as if the user typed it. Resolves `run_id → slot_id`
            /// via the worker registry and delivers through tmux `send-keys`.
            /// Used by `bossctl agents send`. Returns `WorkError` if the run
            /// is unknown, has no tmux-hosted pane, or the write is refused.
            SendInputToWorker {
                run_id: String,
                text: String,
            },

            /// Replace the coordinator session handoff with `body`. Written by the
            /// coordinator session itself (`boss handoff write`), never
            /// synthesized by the engine. The engine stamps the write with the
            /// current time and the writing session's spawn token, which is what
            /// lets the next session judge staleness. Rejected with
            /// [`FrontendEvent::WorkError`] when `body` is blank or exceeds the
            /// engine's size cap — a handoff is a brief, not a transcript. Replies
            /// with [`FrontendEvent::CoordinatorHandoffSet`].
            /// Requires coordinator peer ancestry and the private session authorization;
            /// an omitted credential from an older client fails closed.
            SetCoordinatorHandoff {
                #[serde(default)]
                body: String,
                /// Session credential from the private start brief, never an environment variable.
                #[serde(default)]
                authorization: String,
                /// Optional compare-and-swap token matching the last `write_id`
                /// seen by the caller. When omitted and `coordinator_handoff_cas`
                /// is enabled, the engine checks the latest `write_id` delivered
                /// to the calling spawn token. If that spawn has never observed a
                /// write, the engine compares against the empty/missing sentinel
                /// rather than writing unconditionally.
                #[serde(default, skip_serializing_if = "Option::is_none")]
                expected_write_id: Option<String>,
                /// Optional structured shared-facts mutation (`fact add|update|remove`
                /// or `retire-legacy`). When absent, performs a legacy/reset write
                /// (routed to per-instance reset notes while
                /// `coordinator_structured_handoff` is enabled).
                #[serde(default, skip_serializing_if = "Option::is_none")]
                mutation: Option<crate::types::CoordinatorHandoffMutation>,
            },

            /// Enable or disable a registered host. Disabled hosts receive no
            /// new work dispatches. Replies with [`FrontendEvent::HostUpdated`]
            /// on success or [`FrontendEvent::Error`] when the id is unknown.
            SetHostEnabled {
                id: String,
                enabled: bool,
            },

            /// Token-authenticated shutdown. The engine writes a random token
            /// to `~/Library/Application Support/Boss/engine-control.token`
            /// (mode 0600) at startup; callers that want to ask the engine to
            /// exit cleanly read the token file and send it here. The engine
            /// validates the token verbatim and, on match, replies with
            /// [`FrontendEvent::ShutdownAccepted`] then triggers the same
            /// graceful-shutdown path SIGTERM takes. A mismatch replies with
            /// [`FrontendEvent::ShutdownRejected`] and records an audit entry.
            ///
            /// Replaces SIGTERM as the everyday "restart engine" gesture — see
            /// issue #705. The macOS app, `boss engine stop`, and bossctl all
            /// take this route; SIGTERM remains the OS-shutdown fallback.
            Shutdown {
                token: String,
            },

            /// App reports that it can once again host worker panes — sent after
            /// `GhosttyRuntime` observes `NSWorkspace.didWakeNotification` /
            /// `screensDidWakeNotification` and confirms an active display is
            /// present. Without this, a sleep/wake cycle that briefly stranded a
            /// viewer attach (`ghostty_surface_new` returning NULL for the #800
            /// no-active-display condition) only gets redispatched on the next
            /// periodic sweep/heartbeat tick, which can lag the wake by up to a
            /// minute. The engine reacts by kicking the scheduler immediately so
            /// any work stranded by the sleep is redispatched as soon as the app
            /// can host it again. Fire-and-forget; no response expected.
            SpawnCapabilityRestored,

            /// Boss-tier RPC: tear down (token-verified) the tmux session hosting
            /// `run_id`, detach the app viewer, and release the cube workspace
            /// its execution still holds.
            /// Used by `bossctl agents stop`. Idempotent — duplicate requests
            /// (or one racing with completion-detection) collapse to a no-op
            /// on the second pass.
            StopRun {
                run_id: String,
            },

            Subscribe {
                topics: Vec<String>,
            },

            Unsubscribe {
                topics: Vec<String>,
            },

}
    };
}

pub(super) use remaining_requests;
