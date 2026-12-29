//! Remaining request variants, alphabetically from ReadCiJobLog.

macro_rules! remaining_requests {
    ($($first:tt)*) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        pub enum FrontendRequest {
            $($first)*
            /// `bossctl ci log`. Replies with [`crate::CiJobLogExcerpt`].
            ReadCiJobLog {
                /// The calling worker's run id (`boss ci log`), confining the
                /// read to that run's own PR. `None` from non-worker callers.
                #[serde(default, skip_serializing_if = "Option::is_none")]
                run_id: Option<String>,
                /// A PR reference; workers may also pass a bare number.
                pr: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                job: Option<String>,
            },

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

            /// Append an effort-level escalation event. The engine assigns `id`
            /// and `created_at`; the caller passes the original and new levels
            /// and the markers recorded against the row at creation.
            /// Replies with [`FrontendEvent::EffortEscalationRecorded`].
            RecordEffortEscalation {
                work_item_id: String,
                original_level: crate::EffortLevel,
                new_level: crate::EffortLevel,
                markers: Vec<String>,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                rule_id: Option<String>,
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

            /// App reports the capability IDs compiled into this build. The
            /// engine updates its in-memory capability registry so the flag
            /// system can detect when a flag is enabled but its backing
            /// capability is absent. Sent once per session immediately after
            /// [`Self::RegisterAppSession`] is acknowledged. Replies with
            /// [`FrontendEvent::FeatureFlagsList`] so the flag pane
            /// immediately reflects accurate `capability_present` state.
            RegisterCapabilities {
                capability_ids: Vec<String>,
            },

            /// Close a candidate without creating work.
            RejectCandidate {
                id: String,
                reason: Option<crate::CandidateRejectReason>,
            },

            /// Boss-tier RPC: release a previously-placed [`Self::HoldRun`] hold
            /// on `run_id`, restoring the idle-park/auto-reap sweeps' normal
            /// behavior for it. Idempotent — releasing a run with no hold in
            /// place still replies `RunHoldReleased`. Used by `bossctl agents
            /// release-hold`. Replies with [`FrontendEvent::RunHoldReleased`].
            ReleaseHoldRun {
                run_id: String,
            },

            /// Release a project's staged auto-populate batch (design
            /// §"Operator review checkpoint"): flips `autostart = true` on every
            /// non-deleted task tagged with the project's live `planner_runs`
            /// row (`outcome = 'staged'`), so the normal dispatcher picks them up
            /// on its next pass. Errors if there is no staged run for the
            /// project (nothing to release, or it was already released).
            /// Replies with [`FrontendEvent::ReleaseProjectResult`].
            ReleaseProject {
                project_id: String,
            },

            /// App notifies the engine that a review terminal window has closed
            /// and the associated workspace lease should be released. This is
            /// fire-and-forget: the engine logs failures but does not reply.
            ReleaseReviewTerminal {
                lease_id: String,
            },

            /// Drop the `(dependent, prerequisite, relation)` edge. No-op if
            /// the edge does not exist (mirrors `boss <kind> delete` on an
            /// already-archived row).
            RemoveDependency {
                #[serde(flatten)]
                input: RemoveDependencyInput,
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

            ReorderProjectTasks {
                project_id: String,
                task_ids: Vec<String>,
                /// The card the user moved, set by the board's Move Up/Down. When
                /// present a refusal comes back as [`FrontendEvent::WorkItemRefused`]
                /// naming this card; when absent (the CLI) it is a plain `WorkError`.
                #[serde(default, skip_serializing_if = "Option::is_none")]
                moved_task_id: Option<String>,
            },

            /// Background coordinator only: replace an item filed in the wrong product with one in the product that owns
            /// the named repository (or the named product), in one transaction. The replacement carries the brief,
            /// effort, reasoning and autostart setting; dependency edges move to it (new edge first, then the old one is
            /// removed); open worker questions on the old item close and it is archived with a reason naming the
            /// replacement. Refused when the old item has a live run or a pull request. Replies with
            /// [`FrontendEvent::WorkItemCreated`] for the replacement.
            RepairMisfiledItem {
                event_id: String,
                item_id: String,
                #[serde(default)]
                product_id: Option<String>,
                #[serde(default)]
                target_repo: Option<String>,
                reason: String,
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

            /// App reports which product its chooser is now set to, so the
            /// engine — not the app, and not a coordinator-side cache — is the
            /// system of record for the current selection. `product_id` is
            /// `None` when nothing is selected (the app cleared its chooser,
            /// e.g. after the selected product was archived).
            ///
            /// Sent on every selection change and once on (re)connect, so a
            /// restarted engine relearns the selection from the app rather than
            /// persisting it. The engine holds it in memory for the lifetime of
            /// the reporting app session and drops it when that session goes
            /// away — a stale selection from a dead app would be exactly the
            /// confident-but-wrong answer [`Self::GetSelectedProduct`] exists to
            /// prevent.
            ///
            /// Only the registered app session may call this: it is a report of
            /// UI state, not a way to set it. A report from any other session is
            /// rejected, so no CLI can steer the chooser through this path.
            ReportSelectedProduct {
                #[serde(default, skip_serializing_if = "Option::is_none")]
                product_id: Option<String>,
            },

            /// Coordinator proposal only; confirmation requires the pinned app process.
            RequestCriticalPriority {
                ids: Vec<String>,
                ask: String,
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

            /// Interactive coordinator and user research workspace lease/release
            /// (`bossctl workspace lease` / `bossctl workspace release`). The
            /// operation sits flat beside `type` under `op`; see
            /// [`crate::ResearchWorkspaceOperation`]. Refused to `Worker`,
            /// `Progression`, and `BackgroundCoordinator`. Replies with
            /// [`FrontendEvent::ResearchWorkspaceResult`].
            ResearchWorkspace {
                #[serde(flatten)]
                operation: crate::ResearchWorkspaceOperation,
            },

            /// Consume an unexpired request after an app confirmation or denial.
            ResolveCriticalPriorityRequest {
                id: String,
                confirm: bool,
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

            ResolveGatekeeperEvent {
                event_id: String,
                outcome: crate::GatekeeperOutcome,
                resolution: crate::GatekeeperResolution,
            },

            /// Read-only: resolve a project's design-doc pointer into the
            /// structured [`ResolveProjectDesignDocOutput`] the UI consumes.
            /// Engine-side this is `WorkDb::resolve_project_design_doc`
            /// composed with a cheap check against the engine's in-flight
            /// execution list to populate
            /// [`ProjectDesignDocState::Resolved::workspace_path`].
            /// No DB writes; no topic events.
            ResolveProjectDesignDoc {
                project_id: String,
            },

            /// Reopen a rejected or lapsed candidate for review.
            RestoreCandidate { id: String },

            /// Inverse of [`Self::DeleteWorkItem`]: clear the `deleted_at`
            /// tombstone on a soft-deleted task, making it visible again. The
            /// `id` accepts a canonical `task_…` id or a friendly short id
            /// (`T<n>`); the engine resolves the friendly form against
            /// soft-deleted rows too, so a tombstoned task is still findable.
            /// Idempotent — restoring an already-live row succeeds as a no-op.
            /// Replies with [`FrontendEvent::WorkItemRestored`] on success.
            RestoreWorkItem {
                id: String,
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

            /// `bossctl ci retry`. Replies with [`crate::CiJobRetryReceipt`].
            RetryCiJob {
                pr: String,
                #[serde(default)]
                job: String,
                reason: String,
            },

            /// User-facing reset for an `in_review` PR that has been blocked
            /// by the CI auto-fix flow. Accepts either a work-item id or a
            /// `ci_remediations` attempt id (the engine resolves an attempt id
            /// to its parent's `work_item_id`). Resets `tasks.ci_attempts_used`
            /// to 0 and, when the parent is `blocked: ci_failure_exhausted`,
            /// flips it back to `in_review` so the next merge-poller sweep
            /// re-fires the auto-fix path.
            RetryCiRemediation {
                /// Either a `ci_remediations` attempt id (`cir_…`) or a
                /// work-item id. The engine handles both shapes.
                selector: String,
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

            /// Scroll the macOS kanban to a work item and highlight its card. Repeated
            /// calls re-pulse without overlapping animations. Accepts canonical ids,
            /// product-qualified short ids, or bare short ids. Bare ids must be unique
            /// across products or resolved by the conversation; viewed product and
            /// item status never break ties. Replies with [`FrontendEvent::WorkItemRevealed`],
            /// [`FrontendEvent::WorkItemRevealAmbiguous`] for remaining cross-product ties,
            /// or [`FrontendEvent::WorkError`] for missing/deleted items, an unavailable
            /// app, or an unknown id format.
            RevealWorkItem {
                id: String,
            },

            /// Mark an active decision as `revoked` (no longer in force, no
            /// successor). Idempotent when already revoked. Replies with
            /// [`FrontendEvent::DecisionUpdated`].
            RevokeDecision {
                id: String,
            },

            /// Enqueue an out-of-schedule triage fire for an automation.
            /// `force = true` bypasses the open-task cap. Replies with
            /// [`FrontendEvent::AutomationRunEnqueued`] when the fire was accepted,
            /// or [`FrontendEvent::WorkError`] if the cap gate blocks it (and
            /// `force` was not set).
            RunAutomation {
                automation_id: String,
                force: bool,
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

            /// Pause or resume automation-originated activity. When `paused = true`
            /// the engine holds NEW automation activity: the automation scheduler
            /// (and `bossctl` / `boss automation run`'s manual fire) stop starting
            /// triage passes, and `drain_ready_queue` stops claiming executions
            /// bound for the automation pool (both fresh triage executions and
            /// tasks a triage worker produces) until a subsequent
            /// `SetAutomationPaused { paused: false, .. }` call. Already-running
            /// automation workers are NOT interrupted — they complete normally,
            /// including recording whatever task their triage decision produces.
            /// The flag is persisted to `state.db` so it survives an engine
            /// restart. Idempotent: pausing while already paused (or resuming
            /// while already running) is a no-op.
            ///
            /// `reason` is **required** when `paused = true` — the engine rejects
            /// a missing or empty reason with [`FrontendEvent::WorkError`] rather
            /// than falling back to a default, so automation can never be paused
            /// anonymously. Ignored when `paused = false`; resuming always clears
            /// any previously-stored reason. `bossctl automation pause` also
            /// requires `--reason` client-side (clap rejects the invocation
            /// outright when it is omitted) — no default is synthesized at
            /// either layer.
            ///
            /// Independent of [`FrontendRequest::SetDispatchPaused`]: a dispatch
            /// pause already holds automation-pool *spawns* (automation rows are
            /// not exempt from it, same as main-pool rows) but does not stop the
            /// automation scheduler from creating new triage executions — they
            /// just queue `ready` until dispatch resumes. This flag additionally
            /// stops those triage passes from starting in the first place, which
            /// matters when the goal is curbing runaway automation-produced work
            /// items rather than just throttling dispatch. Toggling one flag never
            /// changes the other. Replies with [`FrontendEvent::AutomationStateResult`].
            SetAutomationPaused {
                paused: bool,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                reason: Option<String>,
            },

            /// Set the largest number of concurrent Bedrock workers the
            /// adaptive limit may reach. Not the live limit, which still starts
            /// at 1 and has to earn each step. The engine refuses values outside
            /// `1..=upper_bound` of [`crate::BedrockMaxWorkersSetting`] and
            /// replies with [`crate::FrontendEvent::DriverTrafficSplitResult`].
            SetBedrockMaxWorkers { max_workers: u32 },

            /// Set the monthly Bedrock dollar limit in whole US dollars (`0` blocks
            /// all new Bedrock launches; there is no unlimited value). Replies with
            /// [`FrontendEvent::DriverTrafficSplitResult`] including the live
            /// `bedrock_budget` snapshot.
            SetBedrockMonthlyBudget {
                limit_usd: u32,
            },

            /// Set (or clear) a work item's per-PR `tasks.ci_attempt_budget`
            /// override. Pass `Some(n)` (clamped server-side to `0..=10`) or
            /// `None` (clear → product default applies). Backs
            /// `boss engine ci budget set`.
            SetCiBudget {
                work_item_id: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                budget: Option<i64>,
            },

            /// Human engine setting, independent of the six-way driver allocation.
            SetCodexSolPercentage {
                percentage: u8,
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

            /// Set the interactive-pool concurrency cap that `drain_ready_queue`
            /// enforces separately from the underlying 32-slot interactive pool
            /// (legacy slots 1–16 and 45–60; see `MAX_CONCURRENT_INTERACTIVE_WORKERS`).
            /// `limit` must be at least 1 — `0` is rejected with
            /// [`FrontendEvent::WorkError`], since it would wedge all mainline
            /// dispatch with no error surface; values above `MAX_WORKER_POOL_SIZE`
            /// (there are no backing slots or panes above that) are clamped down to
            /// it. Persisted to `state.db` so it survives an engine restart.
            /// Raising the cap kicks the scheduler so newly-available capacity is
            /// used immediately rather than sitting idle until the next
            /// naturally-triggered drain pass; lowering it takes effect on the very
            /// next drain pass, since the cap check is re-read live on every pass.
            /// Spilled automation counts toward this cap exactly like mainline work
            /// (see `claim_worker_spill`); the review pool is NOT gated by it and
            /// keeps dispatching from its own pool regardless. Replies with
            /// [`FrontendEvent::DispatchConcurrencyResult`] or
            /// [`FrontendEvent::WorkError`] when `limit == 0`.
            SetDispatchConcurrency {
                limit: usize,
            },

            /// Pause or resume global dispatch. When `paused = true` the engine
            /// stops dispatching new executions from every source (auto-dispatch,
            /// reconciliation, dependency-gate-clear, manual start) until a
            /// subsequent `SetDispatchPaused { paused: false, .. }` call.
            /// Already-running executions are NOT interrupted — they complete
            /// normally. The flag is persisted to `state.db` so it survives an
            /// engine restart. Idempotent: pausing while already paused (or
            /// resuming while already running) is a no-op.
            ///
            /// `reason` is **required** when `paused = true` — the engine rejects
            /// a missing or empty reason with [`FrontendEvent::WorkError`] rather
            /// than falling back to a default, so dispatch can never be paused
            /// anonymously (this is what
            /// [`crate::PauseReason`] enforces at the engine layer). Ignored when
            /// `paused = false`; resuming always clears any previously-stored
            /// reason, so a later pause never inherits a stale one. `bossctl
            /// dispatch pause` also requires `--reason` client-side (clap rejects
            /// the invocation outright when it is omitted) — no default is
            /// synthesized at either layer. Programmatic pausers (e.g. the
            /// spawn-capability circuit breaker) always supply their own specific
            /// reason.
            ///
            /// Independent of [`FrontendRequest::SetAutomationPaused`]: this pause
            /// already holds automation-pool executions from claiming a slot (they
            /// are not exempt, same as main-pool rows) but does NOT stop the
            /// automation scheduler from creating new triage executions or a
            /// running triage worker from recording a produced task — those keep
            /// queueing and drain once dispatch resumes. Pausing dispatch never
            /// sets or implies the automation-pause flag, and vice versa. Replies
            /// with [`FrontendEvent::DispatchStateResult`].
            ///
            /// `scope` chooses what the pause holds (see [`DispatchPauseScope`]).
            /// Absent means the default, [`DispatchPauseScope::NewWork`]: new work is
            /// held and PR-review / review-guide executions stay exempt.
            /// [`DispatchPauseScope::AllSpawns`] holds every pool, reviews included —
            /// for when the spawn path itself is suspect. Ignored when
            /// `paused = false`.
            SetDispatchPaused {
                paused: bool,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                reason: Option<String>,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                scope: Option<DispatchPauseScope>,
            },

            /// Override driver pacing. Replies with [`crate::FrontendEvent::DriverTrafficSplitResult`].
            SetDriverPacingOverride {
                driver: String,
                #[serde(default)]
                override_mode: crate::types::DriverPacingOverride,
            },

            /// Set one driver's traffic level (Off / A little / Normal / A lot).
            /// The engine converts the full set of levels into percentages,
            /// persists both, and replies with
            /// [`FrontendEvent::DriverTrafficSplitResult`]. Changing one
            /// driver's level never changes another driver's level. The last
            /// driver that is on cannot be set to Off. Setting exact
            /// percentages through [`Self::SetDriverTrafficSplit`] returns to
            /// a custom split.
            SetDriverTrafficLevel {
                driver: String,
                level: DriverTrafficLevel,
            },

            /// Set the driver traffic split: how eligible `standard`-reasoning
            /// implementation work (`task_implementation`, `chore_implementation`,
            /// `revision_implementation`) is allocated across six shares for the
            /// `grok`, `claude`, `codex`, `agy`, `agy-3p`, and `kiro` slugs.
            ///
            /// The six shares must sum to exactly 100. A split that does not is
            /// **rejected** with [`FrontendEvent::WorkError`] — never clamped,
            /// redistributed, or normalised into something valid-looking. Up to five
            /// shares may be `0`, and a share of `0` sends that driver
            /// literally nothing — 0% is off for allocated work. Explicit per-item
            /// or product pins still route to a driver at 0%.
            ///
            /// Persisted to `state.db` as a single value, so an edit is one atomic
            /// write no concurrent dispatch can observe half-applied, and it
            /// survives an engine restart. Applies to executions created from this
            /// point on only — an execution already dispatched keeps whatever
            /// driver it was recorded with at creation time; nothing live is
            /// reassigned. Assignment within the eligible slice is a deterministic
            /// hash of the work item's own id against the split's boundaries, not a
            /// per-attempt coin flip, so the same row under the same split always
            /// lands on the same driver. Changing the split moves the boundaries
            /// and therefore reallocates some not-yet-dispatched rows, which is
            /// intended. An explicit `--driver` on a row, or a product's
            /// `default_driver`, always wins over the split.
            /// Replies with [`FrontendEvent::DriverTrafficSplitResult`].
            SetDriverTrafficSplit {
                split: DriverTrafficSplit,
            },

            /// Set an experiment's existing flag pair atomically. Replies with
            /// `FeatureFlagsList`, including effective lane/prerequisite status.
            SetExperimentState {
                name: String,
                state: String,
            },

            /// Toggle one feature flag on or off. The engine updates the
            /// in-memory map and rewrites the on-disk file atomically; the
            /// new value is visible to consumer-side `is_enabled` calls the
            /// moment this request returns. The reply
            /// ([`FrontendEvent::FeatureFlagSet`]) confirms the persisted
            /// state and is the round-trip "the engine has reloaded" signal
            /// the debug pane uses to render the toggle as committed.
            /// `source` names the surface making the change (default: the app).
            SetFeatureFlag {
                name: String,
                enabled: bool,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                source: Option<String>,
            },

            /// Enable or disable a registered host. Disabled hosts receive no
            /// new work dispatches. Replies with [`FrontendEvent::HostUpdated`]
            /// on success or [`FrontendEvent::Error`] when the id is unknown.
            SetHostEnabled {
                id: String,
                enabled: bool,
            },

            /// Per-slot toggle for the live-status summarizer. When
            /// `enabled = false`, the engine stops calling the summarizer for
            /// `slot_id` and clears any existing `live_status`; the UI falls
            /// back to the static pane_summary. Persisted in the engine
            /// metadata table so the choice survives engine restarts.
            /// Idempotent — toggling to the current state is a benign no-op.
            SetLiveStatusEnabled {
                slot_id: u8,
                enabled: bool,
            },

            /// Replace the `[backup.offsite]` off-machine backup configuration.
            /// The engine validates (an enabled config needs an absolute
            /// `destination`; retention cannot be 0/0), persists to
            /// `settings.toml` atomically, and replies with
            /// [`FrontendEvent::OffsiteBackupSettings`] carrying the saved
            /// values. The engine reads this section at startup, so a change
            /// takes effect on the next engine restart.
            SetOffsiteBackup {
                enabled: bool,
                #[serde(default)]
                destination: Option<String>,
                keep_hourly: u32,
                keep_daily: u32,
            },

            /// Set the largest number of concurrent OpenRouter workers
            /// (default 1). Work over the maximum waits; lowering it stops no
            /// running worker. The engine refuses values outside
            /// `1..=upper_bound` of [`crate::OpenRouterMaxWorkersSetting`] and
            /// replies with [`crate::FrontendEvent::DriverTrafficSplitResult`].
            SetOpenRouterMaxWorkers { max_workers: u32 },

            /// Set (or clear) a product's `default_driver`. `driver` is a
            /// driver slug stored verbatim; `None` clears the column (the
            /// engine resolves `NULL` to `"claude"`). The engine does NOT
            /// validate the slug — driver registration is engine-side.
            /// Returns the updated product wrapped in `WorkItemUpdated`.
            SetOpenRouterWeeklyBudget {
                limit_usd: u32,
            },

            SetProductDefaultDriver {
                product_id: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                driver: Option<String>,
            },

            /// Set (or clear) a product's `default_model` per the
            /// effort-and-model-estimation design (PR #370). `model` is a
            /// claude model slug stored verbatim; `None` clears the column.
            /// The engine does NOT validate the slug — claude is the source
            /// of truth on what `--model` accepts (design §Q3). Returns the
            /// updated product wrapped in `WorkItemUpdated`.
            SetProductDefaultModel {
                product_id: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                model: Option<String>,
            },

            /// Set (or clear) a product's editorial rules. `rules = None` in
            /// the input clears the stored blob; the product reverts to the
            /// engine defaults (strip known Boss identifiers, no template
            /// enforcement). Returns [`FrontendEvent::WorkItemUpdated`] carrying
            /// the updated product row, or [`FrontendEvent::WorkError`] if the
            /// product is not found.
            SetProductEditorialRules {
                #[serde(flatten)]
                input: SetProductEditorialRulesInput,
            },

            /// Bind (or unbind) an external tracker on a product. When `unset`
            /// is `true`, both `external_tracker_kind` and
            /// `external_tracker_config` are cleared. Otherwise both `kind` and
            /// `config` must be present; the engine passes `config` through the
            /// tracker impl's `validate_config` before persisting. Replies with
            /// [`FrontendEvent::WorkItemUpdated`] carrying the updated product
            /// row, or [`FrontendEvent::WorkError`] on validation failure.
            SetProductExternalTracker {
                #[serde(flatten)]
                input: SetProductExternalTrackerInput,
            },

            /// Set (or clear) a product's `merge_mechanism` (per the Trunk
            /// merge-queue integration design's "Per-product merge mechanism"
            /// setting). `mechanism` is the raw setting string (`"direct"` /
            /// `"trunk_queue"`); `None` clears the column, which resolves to
            /// `direct`. The engine validates the value against
            /// `MergeMechanism::parse` and rejects unknown values. Returns the
            /// updated product wrapped in `WorkItemUpdated`.
            SetProductMergeMechanism {
                product_id: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                mechanism: Option<String>,
            },

            /// Set (or clear) a project's design-doc pointer. Persists the
            /// three `projects.design_doc_*` columns per
            /// [`SetProjectDesignDocInput`]'s semantics and replies with the
            /// updated `Project` row wrapped in a `WorkItemUpdated` event —
            /// same shape `UpdateWorkItem` returns for any other property
            /// edit, so existing kanban subscribers refresh without special
            /// casing. Publishes a `work_invalidated` topic event on the
            /// project's product so other connected clients see the change.
            SetProjectDesignDoc {
                #[serde(flatten)]
                input: SetProjectDesignDocInput,
            },

            /// Persist two distinct registered review-capable drivers for newly dispatched pre-merge batches. Batches
            /// already collecting keep their persisted members. Replies with [`FrontendEvent::ReviewDriversResult`].
            SetReviewDrivers {
                drivers: ReviewDrivers,
            },

            /// Set one per-installation setting: `enabled` for booleans, `value` for strings, `int_value` for integers.
            /// `settings.toml` is written atomically before the [`FrontendEvent::SettingSet`] reply confirms the
            /// persisted value.
            SetSetting {
                key: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                enabled: Option<bool>,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                value: Option<String>,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                int_value: Option<i64>,
            },
            /// Set (or clear) a task's per-task doc pointer. Independent of
            /// `kind` — any leaf work item may carry one. Persists the three
            /// `tasks.doc_*` columns per [`SetTaskDocPointerInput`]'s semantics
            /// and replies with the updated `Task` row wrapped in a
            /// `WorkItemUpdated` event — same shape `UpdateWorkItem` returns.
            /// Publishes a `work_invalidated` topic event on the task's product
            /// so other connected clients see the change (and `get_work_tree`
            /// re-resolves `doc_link_state`).
            SetTaskDocPointer {
                #[serde(flatten)]
                input: SetTaskDocPointerInput,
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

            /// Start a complete project's postmortem, or return the existing one.
            /// Refuses while open tasks or planning remain.
            StartProjectPostmortem {
                project_id: String,
            },

            /// Boss-tier RPC: tear down (token-verified) the tmux session hosting
            /// `run_id`, detach the app viewer, and release the cube workspace
            /// its execution still holds.
            /// Used by `bossctl agents stop`. Idempotent — duplicate requests
            /// (or one racing with completion-detection) collapse to a no-op
            /// on the second pass.
            StopRun {
                run_id: String,
            },

            /// Worker → engine: store one image for the worker's own verification and
            /// local inspection,
            /// synchronously validated and copied into the engine's blob store
            /// before the reply.
            ///
            /// **The worker submits a path, not bytes.** The engine opens the file
            /// itself, which keeps a multi-megabyte PNG off the socket and makes the
            /// stored bytes the ones actually on disk rather than a re-encoding. That
            /// only works because worker and engine share a machine — the same
            /// local-peer constraint the proposal API already carries, and the same
            /// [`ProposalErrorCode::NoLocalPeer`] refusal for a caller that does not.
            ///
            /// Because the engine reads a path the *worker* chose, the path is
            /// confined: it must resolve inside the attributed execution's cube
            /// workspace or under a system temp dir, and the bytes must be a real PNG
            /// or JPEG by magic number. A worker cannot use this verb to pull an
            /// arbitrary file into an HTTP-served store.
            ///
            /// Validated against the caps in `boss_protocol::types::attachment`
            /// (size, pixel dimensions, per-execution and per-work-item counts).
            /// Every violation is a **loud** typed refusal — nothing is downscaled,
            /// truncated, or silently dropped.
            ///
            /// Idempotent on `(execution_id, content_digest, caption)`:
            /// resubmitting the same image with the same caption inside one
            /// run returns the existing row with `already_stored: true` rather
            /// than duplicating it, so a retried command is safe. Submitting
            /// the same image with a different caption creates its own row
            /// sharing the single stored blob.
            ///
            /// Replies with [`FrontendEvent::AttachmentStored`] or
            /// [`FrontendEvent::ProposalRejected`].
            SubmitAttachment {
                run_id: String,
                /// Path to the image, as the worker sees it. Absolute, or relative to
                /// the engine's cwd — which is almost never what a worker means, so
                /// the CLI absolutises it against the worker's cwd before sending.
                path: String,
                /// One line on what the image shows. Optional but strongly
                /// encouraged: it is the caption the gallery renders, and "what am I
                /// looking at" is the local inspector's first question.
                #[serde(default, skip_serializing_if = "Option::is_none")]
                caption: Option<String>,
            },

            /// Worker → engine: submit one typed proposal, synchronously validated
            /// and persisted before the reply.
            ///
            /// This is the mediated replacement for the marker/fenced-block seams.
            /// Its defining property is that a malformed submission comes back as a
            /// typed, field-level [`FrontendEvent::ProposalRejected`] *while the
            /// worker is still running*, so it can fix and retry — rather than
            /// failing a transcript scrape at Stop, when nothing can be done about it.
            ///
            /// **Attribution is verified identity.** The engine derives which
            /// execution is proposing from the socket peer's pid (walked up to a
            /// registered worker run), never from a field on this request.
            /// `run_id` — the caller's own `BOSS_RUN_ID`, i.e. `work_executions.id` —
            /// is a **cross-check, not a credential**: the engine rejects when it
            /// disagrees with the peer-resolved run, which catches a misconfigured
            /// env or a command copy-pasted between worker panes. A connection with
            /// no local peer pid (a remote SSH worker) is rejected outright in v1.
            ///
            /// **Idempotent** on `(execution_id, idempotency_key)`: a resubmission
            /// returns the existing row with `already_submitted: true` rather than
            /// erroring or duplicating, so a retried command and a resumed run are
            /// both safe. Omit `idempotency_key` and the engine derives one from the
            /// execution id, kind, and a content hash of the canonicalised payload.
            ///
            /// Rate-capped per execution (32 total, 8 per kind) — runaway-loop
            /// protection, not scarcity. Replies with
            /// [`FrontendEvent::ProposalSubmitted`] or
            /// [`FrontendEvent::ProposalRejected`].
            SubmitProposal {
                run_id: String,
                kind: ProposalKind,
                /// The kind-matched payload object (see the per-kind payload structs
                /// in `boss_protocol::types::proposal`). Carried as raw JSON rather
                /// than a typed enum so validation happens in the engine, where a
                /// missing/misspelled/mistyped key becomes a per-field complaint
                /// instead of one positional serde error at the wire boundary.
                payload: serde_json::Value,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                idempotency_key: Option<String>,
            },

            Subscribe {
                topics: Vec<String>,
            },

            /// Mark an active decision as `superseded` by a successor decision.
            /// Both ids must be on the same product; the successor must be
            /// `active`. Replies with [`FrontendEvent::DecisionUpdated`] carrying
            /// the superseded (predecessor) row.
            SupersedeDecision {
                id: String,
                successor_id: String,
            },

            /// Trigger an immediate reconcile pass for a single product's external
            /// tracker binding. Runs the same per-product logic as the periodic
            /// loop but synchronously in response to an explicit request. Useful
            /// for `boss product sync-external-tracker <selector>`. Replies with
            /// [`FrontendEvent::ExternalTrackerSyncStarted`] when the pass starts,
            /// or [`FrontendEvent::WorkError`] if the product has no binding.
            SyncProductExternalTracker {
                product_id: String,
            },

            /// Tail the most recent transcript chunk for `run_id` (`exec_*` or `run_*` id; `bossctl agents transcript`
            /// passes the execution id, programmatic callers may pass the `work_runs` id). Resolves the transcript path via
            /// the dispatcher's in-memory cache, falling back to either DB namespace, and returns trailing `lines` raw JSONL.
            ///
            /// Error shapes (all `WorkError`, distinguishable by message prefix so callers can branch):
            /// - `transcript not yet available for run <id>: …` — known and live, but no hook has carried a `transcript_path`
            ///   yet; transient, retry in a few seconds (distinguishes a buffering live worker from an unknown id).
            /// - `run <id> has no transcript path recorded` — known and terminal, never persisted a transcript path.
            /// - `unknown run: <id>` — no live entry and no DB row matches.
            TailRunTranscript {
                run_id: String,
                lines: usize,
            },

            /// Background coordinator only: accept (optionally with edits), reject with a recorded reason, or forward as a
            /// human card one pending member (`atn_…` or `prp_…`) of an evaluating `followup_proposals` gatekeeper event.
            /// Replies with [`FrontendEvent::GatekeeperEvent`].
            TriageFollowupProposal {
                event_id: String,
                member_id: String,
                action: crate::GatekeeperFollowupAction,
            },

            /// Re-fire the automated review pipeline for a PR on demand (`bossctl review start --pr <n>`). Enqueues a fresh
            /// `pr_review` execution against the work item bound to `pr_number` (the same path `pr_review_recovery` uses),
            /// useful for post-hoc review after a dead reviewer or deliberate re-review after new commits. `repo`
            /// disambiguates when the same PR number exists in multiple repos (mirrors `FindWorkItemsByPr`). Replies with
            /// [`FrontendEvent::PrReviewTriggered`], or `WorkError` if unbound/ambiguous, no open PR, terminal, or live.
            TriggerPrReview {
                pr_number: i64,
                #[serde(default)]
                repo: Option<String>,
            },

            /// Store the Trunk org API token provisioned by `boss engine trunk set-token` (read from stdin/prompt, never
            /// argv). Persisted to the OS keychain; never logged or written to the DB/repo. Replies with
            /// [`FrontendEvent::TrunkStatus`].
            TrunkSetToken {
                token: String,
            },

            /// Report whether a Trunk org API token is configured (env override or keychain). Once a `trunk_queue`-mechanism
            /// product exists, also carries a live `getQueue` smoke-check result in `queue_check`. Replies with
            /// [`FrontendEvent::TrunkStatus`].
            TrunkStatus,

            /// Remove the external-tracker binding from a work item. Clears the
            /// `external_ref_*` columns without touching other fields. Replies with
            /// [`FrontendEvent::WorkItemUpdated`] carrying the updated row, or
            /// [`FrontendEvent::WorkError`] if the work item is not found.
            UnlinkWorkItemExternalRef {
                work_item_id: String,
            },

            /// Undo an auto-populate batch (design §"Undo / rollback"):
            /// soft-deletes every task tagged with `run_id`'s `planner_runs.id`
            /// that has no execution yet (i.e. was never released and
            /// dispatched), and deletes the `planner_runs` row itself — clearing
            /// the per-project idempotency gate so a corrected re-plan can run.
            /// Tasks that already have an execution are preserved and included
            /// in the response for explicit follow-up.
            /// Replies with [`FrontendEvent::UnpopulateProjectResult`].
            UnpopulateProject {
                project_id: String,
                /// The `planner_runs.id` (`run_…`) to undo.
                run_id: String,
            },

            /// Remove the explicit override for one feature flag so it reads its
            /// registry default again. The engine updates the in-memory map and
            /// rewrites the on-disk file atomically; when the flag has no override
            /// the request is a no-op without rewriting the file. Replies with
            /// [`FrontendEvent::FeatureFlagSet`] carrying the effective value now
            /// in force. `source` names the surface making the change (default:
            /// the app).
            UnsetFeatureFlag {
                name: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                source: Option<String>,
            },

            Unsubscribe {
                topics: Vec<String>,
            },

            /// Apply an `AutomationPatch` to an automation. `None` fields are left unchanged. Replies with [`FrontendEvent::AutomationUpdated`].
            UpdateAutomation {
                id: String,
                patch: AutomationPatch,
            },

            /// Persist the dispatch focus set and immediately reschedule eligible work.
            /// Non-empty sets enable focus mode; `Clear` takes no targets.
            /// Targets accept project/product ids, short ids, or product slugs; any
            /// unresolved target rejects the entire request without changes.
            /// Replies with [`FrontendEvent::DispatchFocusResult`] or [`FrontendEvent::WorkError`].
            UpdateDispatchFocus {
                action: DispatchFocusAction,
                #[serde(default)]
                targets: Vec<String>,
            },

            /// Apply an `IdeaPatch` to an idea. `None` fields are left unchanged. Replies with [`FrontendEvent::IdeaUpdated`].
            UpdateIdea {
                id: String,
                patch: IdeaPatch,
            },

            UpdateWorkItem {
                id: String,
                /// Boxed so `FrontendRequest` stays within clippy's
                /// `large_enum_variant` budget; serde output is identical.
                patch: Box<WorkItemPatch>,
            },

            /// Verify a pending inbox message for its expected purpose and current
            /// coordinator generation. Reset ids expire when the reset ends; authorization
            /// ids expire at turn end, after the coalesce bound, on delivery failure, confirmation timeout, or session replacement.
            /// Replies with [`FrontendEvent::CoordinatorResetRequestStatus`].
            VerifyCoordinatorResetRequest {
                request_id: String,
                /// False for reset requests, true for credential deliveries.
                #[serde(default)]
                authorization: bool,
            },

            /// A page of a worker run's conversation, newest first page when `before_seq` is absent. For live
            /// updates, subscribe to [`worker_conversation_topic`](crate::worker_conversation_topic) first. App only.
            /// Replies with [`FrontendEvent::WorkerConversation`].
            WorkerConversation {
                run_id: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                before_seq: Option<u64>,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                limit: Option<u32>,
            },

            /// Read-only worker-pool claim snapshot. See [`FrontendEvent::WorkerPoolSummaryResult`].
            WorkerPoolSummary,

            /// Read-only cube workspace-pool snapshot. See [`FrontendEvent::WorkspacePoolSummaryResult`].
            WorkspacePoolSummary,
            WriteGatekeeperNotes {
                #[serde(flatten)]
                input: crate::WriteGatekeeperNotesInput,
            },
        }
    };
}

pub(super) use remaining_requests;
