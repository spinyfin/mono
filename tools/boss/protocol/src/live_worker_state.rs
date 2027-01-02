//! Live per-slot worker state, derived from hook events delivered to
//! the engine's events socket.
//!
//! [`LiveWorkerState`] is the source of truth for "what is the worker
//! in slot N doing right now". It is keyed by slot rather than by run
//! id because run records finalise quickly after spawn (the spawn act
//! is the run; the worker's *life* is what `LiveWorkerState` models),
//! and because the slot is the durable identifier the UI cares about
//! — a slot persists across the run-record finalisation and is what
//! the kanban Doing icon and the per-pane titlebar pill bind to.
//!
//! The activity values mirror the lifecycle hook events:
//! `Spawning` is the initial state set by the engine spawn flow before
//! any hook has fired; `SessionStart(Startup)` leaves `Spawning` for
//! `Idle` and stamps the authoritative model when the hook payload
//! carries one. `SessionStart(Resume)` stamps model + `last_event_at`
//! without leaving `Spawning` (reattach proof-of-life); a stale-activity
//! timer then downgrades `Spawning` → `Idle` once `last_event_at` ages
//! out so a degraded events stream cannot leave the slot advertising
//! "spawning" forever. Once the session is up, activity flip-flops
//! between `Working` (PreToolUse → PostToolUse) and `Idle` (Stop with
//! no pending probe / notification). `WaitingForInput` is set when a
//! `Notification` immediately precedes a `Stop`, indicating claude is
//! paused on a permission prompt. `Errored` and `Terminated` are
//! terminal-ish — `SessionEnd` moves the slot to `Terminated` and the
//! engine's slot allocator clears the entry on release.

use serde::{Deserialize, Serialize};

use crate::ExecutionKind;

/// Declares [`WorkerActivity`] and its `ALL` list from one variant list, so
/// a new variant cannot be left out of `ALL`.
macro_rules! worker_activity_enum {
    ($(#[$em:meta])* pub enum $name:ident { $( $(#[$vm:meta])* $variant:ident ),+ $(,)? }) => {
        $(#[$em])*
        pub enum $name { $( $(#[$vm])* $variant ),+ }

        impl $name {
            /// Every variant, generated from the enum definition.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
        }
    };
}

worker_activity_enum! {
/// Where a worker is in its life. The engine derives this from hook
/// events arriving on the events socket; UI code maps it to a colour
/// or icon variant. Order is roughly "earlier in the lifecycle" →
/// "later", but the type is not totally ordered — `Idle` and
/// `WaitingForInput` may alternate as the worker runs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerActivity {
    /// Engine has asked the app to allocate a pane and started the
    /// shell, but no `SessionStart` hook has fired yet. The default
    /// state stamped at spawn time.
    Spawning,
    /// Most recent event was `PreToolUse` (without a balancing
    /// `PostToolUse`). The worker is mid-tool-call.
    Working,
    /// `Notification` (or a Stop while a notification was pending) —
    /// claude is awaiting a permission prompt or user redirect. The
    /// kanban Doing icon should signal that the human's attention is
    /// needed.
    WaitingForInput,
    /// The worker's turn ended and it is parked on **its own** work: a wait
    /// it declared through `boss propose wait` that has not yet expired.
    /// Nobody needs to answer it — the worker re-wakes itself when the
    /// background command finishes. Never counted as "needs input".
    WaitingOnWork,
    /// A [`Self::WaitingOnWork`] wait expired and the worker has not been
    /// re-woken. Still not a human prompt, but no longer healthy: it is the
    /// engine's stalled/overdue signal for a worker whose own work should
    /// have finished by now.
    WaitOverdue,
    /// `Stop` with no pending probe and no preceding notification.
    /// The worker is between turns, alive but not currently doing
    /// work.
    Idle,
    /// Engine logged an error reading from the worker (malformed hook
    /// payload, repeated socket failure). The slot is still
    /// allocated; the human likely needs to look at logs.
    Errored,
    /// `SessionEnd` fired or the engine released the pane. The entry
    /// is kept around until the slot is reused so callers see the
    /// final state.
    Terminated,
}
}

impl WorkerActivity {
    /// True iff the activity indicates the worker is no longer attached
    /// to its slot — `Terminated` because it exited, `Errored` because
    /// the events socket gave up on it. The remaining activity values
    /// (`Spawning`, `Working`, `WaitingForInput`, `Idle`) all describe
    /// a live, slot-holding worker.
    pub fn is_terminal(&self) -> bool {
        matches!(self, WorkerActivity::Terminated | WorkerActivity::Errored)
    }

    /// True iff a human is what the worker is blocked on — the one state the
    /// app counts under "Needs input". [`Self::WaitingOnWork`] and
    /// [`Self::WaitOverdue`] are deliberately not: the worker is waiting on
    /// work it started itself.
    pub fn needs_human(self) -> bool {
        matches!(self, WorkerActivity::WaitingForInput)
    }

    /// True iff the pane's foreground worker is **parked at its prompt**:
    /// [`Self::Idle`] (between turns), [`Self::WaitingForInput`] (on a
    /// permission prompt / human redirect), or parked on its own declared
    /// wait ([`Self::WaitingOnWork`] / [`Self::WaitOverdue`]). In those postures a typed /
    /// pane write becomes the worker's next prompt under any driver,
    /// so this is the driver-independent floor for pane injection.
    ///
    /// This is **not** the whole injection decision, and callers must not use
    /// it as one. Pre-session [`Self::Spawning`] and the terminal states are
    /// never injectable. Mid-turn [`Self::Working`] depends on the driver: an
    /// interactive-TUI driver (Claude Code, Codex's bare TUI) reads stdin
    /// continuously and holds mid-turn input in its composer, whereas a
    /// foreground process that never reads stdin leaves bytes written
    /// mid-turn lingering in the tty buffer, to be executed by the
    /// interactive shell once it exits (ghostty-codex-pane-viability, Q2
    /// Layer D, measured against the retired `codex exec` shape). The trait
    /// default is the latter, so a driver holds mid-turn input only once it
    /// has measured that it does.
    ///
    /// A driver that holds it may still differ in *when* it acts on it —
    /// Codex folds the buffered prompt into the running turn, Claude starts a
    /// fresh one — which does not change injectability but does mean nothing
    /// may assume one turn boundary per delivered prompt.
    ///
    /// Treating that difference as a property of activity alone is what made
    /// mid-turn probe delivery structurally impossible: the tool-boundary
    /// path fires on `PostToolUse`, where the activity is `Working` by
    /// construction, so a parked-only predicate refuses every probe on every
    /// driver. The driver half of the decision is
    /// `boss_engine_driver::AgentDriver::mid_turn_pane_input`; the engine
    /// combines both in `PaneInputPosture`.
    pub fn accepts_typed_input(self) -> bool {
        matches!(
            self,
            WorkerActivity::Idle
                | WorkerActivity::WaitingForInput
                | WorkerActivity::WaitingOnWork
                | WorkerActivity::WaitOverdue
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            WorkerActivity::Spawning => "spawning",
            WorkerActivity::Working => "working",
            WorkerActivity::WaitingForInput => "waiting_for_input",
            WorkerActivity::WaitingOnWork => "waiting_on_work",
            WorkerActivity::WaitOverdue => "wait_overdue",
            WorkerActivity::Idle => "idle",
            WorkerActivity::Errored => "errored",
            WorkerActivity::Terminated => "terminated",
        }
    }
}

/// Identifies the work item a worker slot was dispatched against.
/// Stamped onto [`LiveWorkerState`] at spawn time so the coordinator
/// can resolve "the worker on chore X" without prompting the user
/// for a slot number — see `bossctl agents list` / `agents status`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkItemBinding {
    /// `task_*` / `chore_*` id of the work item powering this run.
    pub work_item_id: String,
    /// Short human-readable name (the work item's `name` column),
    /// useful when the coordinator renders text output.
    pub work_item_name: String,
    /// `work_executions` row id powering this run. The engine
    /// currently uses the same value for `LiveWorkerState.run_id`,
    /// but exposing it under its semantic name keeps callers honest.
    pub execution_id: String,
}

/// Live runtime status for one allocated worker slot. The shape is
/// flat so it serializes cleanly into both the bossctl JSON output
/// and a frontend-socket push.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveWorkerState {
    /// Recorded launch arms and separate family cost-report attribution.
    #[serde(default)]
    pub experiments: crate::ExecutionExperiments,
    pub slot_id: u8,
    /// Engine-assigned durable persona, independent of the capacity slot.
    /// Remote workers retain a display-only ` (Remote)` host qualifier.
    /// Constructors use execution identity until the engine supplies a lease.
    #[serde(default)]
    pub name: String,
    pub run_id: String,
    /// Model identifier for this worker, e.g. `opus` or `claude-opus-4-7`.
    /// Spawn and adoption seed this from launch configuration, and a
    /// non-empty `SessionStart` report updates it for readers such as
    /// `bossctl` and kanban card details. Distinct from
    /// [`Self::observed_model`]: the worker pane header must read only
    /// `observed_model` so an unconfirmed launch value is never shown as
    /// confirmed.
    pub model: String,
    /// Model identifier actually reported by the driver or harness after
    /// launch. `None` until a `SessionStart` hook, ACP `session/new` /
    /// `session/set_config_option` result, or root-session `usage.jsonl`
    /// record confirms it. Spawn and adoption leave this unset even when
    /// a launch or configuration value is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_model: Option<String>,
    /// Driver slug the worker actually runs on (e.g. `"claude"`, `"codex"`,
    /// `"bedrock"`, `"openrouter"`). Surfaced so the app can name the driver
    /// without inferring it from the model id. `None` for payloads from an
    /// older engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// Tmux pane pid (`#{pane_pid}`). `0` for remote workers or before
    /// the local pane pid has been registered.
    pub shell_pid: i32,
    /// ISO-8601 timestamp of the most recent hook event observed for
    /// this slot. Useful for staleness detection — a worker that has
    /// not emitted any hook in N minutes is likely wedged.
    pub last_event_at: Option<String>,
    /// Tool name in the most recent `PreToolUse` that has not been
    /// balanced by a `PostToolUse`. `None` while the worker is idle.
    pub current_tool: Option<String>,
    /// ISO-8601 timestamp of the most recent `PostToolUse`. Lets
    /// callers compute "tool runtime" or detect a wedged tool.
    pub last_tool_ended_at: Option<String>,
    pub activity: WorkerActivity,
    /// Free-text one-sentence description of what the worker is
    /// doing right now, generated on the engine side from a tail of
    /// the worker's transcript by a cheap summarizer model
    /// (see `engine/live-status-runtime/src/live_status.rs`). `None` while a slot is
    /// `Spawning`, has never been summarized, or has been idle long
    /// enough that the prior text would be misleading. The string is
    /// short (≤120 chars, single line) and intended for direct render
    /// — Doing-card subtitle, Agents-tab worker header subtitle.
    /// Sits alongside [`Self::activity`] rather than replacing it:
    /// the enum is still load-bearing for the kanban dot and gating.
    ///
    /// Always serialized (as `null` while unset) so JSON consumers can
    /// distinguish "engine doesn't know about this field" from "engine
    /// hasn't summarized this slot yet". `serde(default)` keeps the
    /// decode path tolerant of payloads from older engines that omit
    /// the key entirely.
    #[serde(default)]
    pub live_status: Option<String>,
    /// ISO-8601 timestamp of the most recent successful update to
    /// `live_status`. The UI uses this to dim/strike-through stale
    /// values; the engine uses it to drive the timer-floor cadence
    /// in `live_status::tick`. Always serialized (as `null` while
    /// unset) — see `live_status` for why.
    #[serde(default)]
    pub live_status_at: Option<String>,
    /// Set by the engine's transient-recovery sweep
    /// (`engine/src/transient_recovery.rs`) while this slot is being
    /// auto-recovered from a transient Claude API error (529/5xx/network),
    /// e.g. `"recovering from API error (attempt 2/5)"`. Distinct from
    /// [`Self::live_status`] — that field is owned by the summarizer loop,
    /// which clears it after `IDLE_CLEAR_AFTER` of continuous `Idle`
    /// activity; a wedged-on-error worker is idle for far longer than
    /// that grace period, so coupling the recovery banner to the same
    /// field would have it wiped before a human ever saw it. Cleared as
    /// soon as any hook event arrives for the slot (proof the worker
    /// picked the nudge back up), or when the slot is released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_status: Option<String>,
    /// Epoch seconds for an automatic recovery resume, formatted by clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_resume_at: Option<i64>,
    /// Suspected driver hang; diagnostic only, never a terminal activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hung_since: Option<String>,
    /// Work item this run was dispatched against. `None` for spawns
    /// that happen outside the work-item dispatch path (today: tests
    /// and any future direct-launch flow that bypasses the work
    /// tables).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_name: Option<String>,
    /// Per-product short id of the bound work item (`T<n>` / `P<n>`).
    /// `None` when the pane has no work item or the row predates short ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_short_id: Option<i64>,
    /// Display owner; the raw binding still routes lifecycle events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owning_work_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owning_work_item_title: Option<String>,
    /// Product that owns the bound work item. Lets the Agents pane
    /// reveal the card without a second lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<String>,
    /// Display name of [`Self::product_id`], as the left nav shows it. The
    /// Agents pane header leads with it because short ids are only unique
    /// within a product. `None` when the pane has no work item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    /// GitHub PR URL bound to the work item, when one exists. Updated
    /// mid-run once a `cube pr create` / `gh pr create` URL is verified
    /// against this execution's branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// Attributed worker pool this run belongs to: `"main"`,
    /// `"automation"`, or `"review"`. Independent of which physical
    /// slot it occupies — automation work can spill into a main-pool
    /// spill-page slot and still reports `"automation"` here, matching
    /// [`crate::WorkerPoolEntry::name`] / the coordinator's
    /// attributed-pool label. `None` for spawns outside the work-item
    /// dispatch path (tests; any future direct-launch flow).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Execution kind of the run powering this slot (e.g.
    /// `"task_implementation"`, `"automation_triage"`, `"pr_review"`),
    /// matching [`crate::ExecutionKind::as_str`]. Surfaced so
    /// `bossctl agents list` can show what kind of work a live pane is
    /// doing without a separate execution-table join. `None` for
    /// spawns outside the work-item dispatch path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// True while an operator has placed an explicit hold on this run via
    /// `bossctl agents hold` — exempting it from the idle-park and
    /// auto-reap sweeps until released or the run ends. Surfaced so
    /// `bossctl agents list`/`status` can show held workers distinctly
    /// from a normal `idle` row. `#[serde(default)]` keeps decode
    /// tolerant of payloads from older engines that omit the key.
    #[serde(default)]
    pub held: bool,
    /// Reason the worker declared via `boss propose wait`, if an unexpired
    /// wait is currently holding the produce-a-PR nudge ladder. Surfaced
    /// on `bossctl agents list`/`status` and the app's agent status.
    /// `skip_serializing_if` keeps older consumers' snapshots compact when
    /// no wait is active; `serde(default)` keeps decode tolerant of
    /// payloads from older engines that omit the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_reason: Option<String>,
    /// ISO-8601 expiry of the active worker-declared wait, when one is
    /// set. Same omit/default contract as [`Self::wait_reason`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_expires_at: Option<String>,
    /// `Some(true)` for a local worker hosted in a tmux session — stamped
    /// once, at spawn (or from the durable run row on re-adoption).
    /// `Some(false)` marks a local run whose durable tmux stamp is missing:
    /// an invariant failure that clients must surface as unavailable, never
    /// a supported hosting mode. `None` for remote workers, which have no
    /// local pane at all, or for payloads from an older engine that predates
    /// this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_hosted: Option<bool>,
    /// True when this run's pane has no terminal interface of its own and
    /// the client should draw it from the worker conversation feed
    /// (`worker_conversation`). False for terminal-based workers, for remote
    /// workers, and while the `worker_conversation_feed` flag is off. The
    /// engine derives it at registration; only the
    /// `worker_conversation_feed` flag is applied when it builds a snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conversation_feed: bool,
    /// Badge type for the run (`"review"`, `"automation"`, `"design"`,
    /// `"coding"`, `"answer"`), derived by the engine from the execution
    /// kind via [`AgentType::for_execution`]. Kept a plain string on the
    /// wire so a client that meets a value it does not know can render an
    /// Unknown badge instead of failing to decode the whole snapshot —
    /// parse with [`AgentType::parse`]. `None` for spawns outside the
    /// work-item dispatch path and for payloads from an older engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// Stage of an AI review (`"reviewers"` or `"consolidation"`, per
    /// [`crate::ReviewStage::as_str`]) for a `pr_review` run that is a
    /// review-batch member; the engine resolves it from the durable member
    /// role at launch. `None` for every other run, for a legacy memberless
    /// reviewer, and for payloads from an older engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_stage: Option<String>,
    /// Project the dispatched work item belongs to. `None` means the work
    /// is Unfiled (no project) — it is never guessed from the pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Display name of [`Self::project_id`]. `None` when the project is
    /// unfiled or its row could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// Host the run executes on: `"local"` for this machine, otherwise the
    /// registered remote host id. Explicit so membership never infers
    /// locality from slot ranges or a hosting-mode boolean. `None` only for
    /// spawns outside the dispatch path and for payloads from an older
    /// engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// ISO-8601 (UTC) time the execution started. Sorts lexicographically,
    /// so clients order by `(started_at, run_id)`. Re-adopted workers carry
    /// the original execution start, not the adoption time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Why the engine's most recent attempt to attach this worker's viewer
    /// (the app's terminal pane) failed, e.g. the app refused the slot or
    /// the request to the app timed out. `None` while no attempt has been
    /// made yet or the last attempt succeeded, so a client can tell
    /// "connecting" (no viewer yet, nothing failed) from "attach failed".
    /// The engine clears it the moment a later attach succeeds. Only
    /// meaningful for local tmux-hosted workers; remote workers have no
    /// viewer to attach. `serde(default)` keeps decode tolerant of payloads
    /// from an older engine that omits the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_attach_error: Option<String>,
}

/// Host id of workers that run on this machine.
pub const LOCAL_HOST_ID: &str = "local";

/// Badge type of a live worker. A coarser view of [`ExecutionKind`] for
/// display and filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentType {
    Review,
    Automation,
    Design,
    Coding,
    Answer,
}

impl AgentType {
    /// Wire value stamped on [`LiveWorkerState::agent_type`].
    pub fn as_str(self) -> &'static str {
        match self {
            AgentType::Review => "review",
            AgentType::Automation => "automation",
            AgentType::Design => "design",
            AgentType::Coding => "coding",
            AgentType::Answer => "answer",
        }
    }

    /// Inverse of [`Self::as_str`]; `None` for a value this build does not
    /// know, which callers surface as Unknown rather than dropping the row.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "review" => AgentType::Review,
            "automation" => AgentType::Automation,
            "design" => AgentType::Design,
            "coding" => AgentType::Coding,
            "answer" => AgentType::Answer,
            _ => return None,
        })
    }

    /// Map an execution to its badge type. The per-kind match is exhaustive
    /// on purpose: a new [`ExecutionKind`] fails to compile here until it is
    /// given a deliberate mapping.
    ///
    /// Precedence mirrors the engine's attributed-pool label: review kinds
    /// win over everything, then `automation_triage`, then any other kind
    /// whose work item was produced by an automation
    /// (`has_source_automation`), and only then the kind's own type.
    pub fn for_execution(kind: &ExecutionKind, has_source_automation: bool) -> Self {
        let by_kind = match kind {
            ExecutionKind::PrReview | ExecutionKind::PrReviewGuide => AgentType::Review,
            ExecutionKind::AutomationTriage => AgentType::Automation,
            ExecutionKind::ProjectDesign | ExecutionKind::ProductDesign => AgentType::Design,
            ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::CiRemediation
            | ExecutionKind::ConflictResolution => AgentType::Coding,
            ExecutionKind::AnswerAgent => AgentType::Answer,
            // An engine-spawned administrative agent: no human asked for it, so it
            // reads as automation until the app grows a dedicated badge.
            ExecutionKind::Progression => AgentType::Automation,
        };
        if has_source_automation && by_kind != AgentType::Review {
            AgentType::Automation
        } else {
            by_kind
        }
    }
}

/// Membership and ordering metadata the engine stamps on a [`LiveWorkerState`]
/// at spawn and again on adoption, carried alongside the pool/kind routing.
/// Fields mirror the like-named `LiveWorkerState` fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct LiveWorkerMetadata {
    pub agent_type: Option<String>,
    pub review_stage: Option<String>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub host_id: Option<String>,
    pub started_at: Option<String>,
    pub product_id: Option<String>,
    pub product_name: Option<String>,
    pub work_item_short_id: Option<i64>,
    pub owning_work_item_id: Option<String>,
    pub owning_work_item_title: Option<String>,
    pub pr_url: Option<String>,
    pub conversation_feed: bool,
}

impl LiveWorkerState {
    /// Stamp the engine-resolved [`LiveWorkerMetadata`] onto this state.
    pub fn apply_metadata(&mut self, metadata: LiveWorkerMetadata) {
        self.agent_type = metadata.agent_type;
        self.review_stage = metadata.review_stage;
        self.project_id = metadata.project_id;
        self.project_name = metadata.project_name;
        self.host_id = metadata.host_id;
        self.started_at = metadata.started_at;
        self.product_id = metadata.product_id;
        self.product_name = metadata.product_name;
        self.work_item_short_id = metadata.work_item_short_id;
        self.owning_work_item_id = metadata.owning_work_item_id;
        self.owning_work_item_title = metadata.owning_work_item_title;
        self.pr_url = metadata.pr_url;
        self.conversation_feed = metadata.conversation_feed;
    }
}

impl LiveWorkerState {
    /// Initial state for a freshly-spawned slot. Activity is
    /// `Spawning`; [`Self::model`] is whatever the engine launched the
    /// worker with. [`Self::observed_model`] stays unset until a driver
    /// or harness report confirms it. `binding` is the work-item
    /// linkage for the run — pass `None` from call sites that don't
    /// have one (tests; future direct-launch). `pool` and `kind` are
    /// the attributed worker pool (`"main"` / `"automation"` /
    /// `"review"`) and the execution kind (`"task_implementation"`,
    /// …); production dispatch always passes both, tests may leave
    /// them `None`.
    pub fn new_spawning(
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
    ) -> Self {
        Self::new_spawning_with_routing(slot_id, run_id, model, shell_pid, binding, None, None)
    }

    /// Like [`Self::new_spawning`], but also stamps the attributed
    /// worker `pool` and execution `kind` that production dispatch
    /// knows at spawn time. The engine reducer's
    /// `register_spawn_with_capabilities` calls this so
    /// `bossctl agents list` can render pool + kind without joining
    /// the execution table.
    pub fn new_spawning_with_routing(
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
        pool: Option<String>,
        kind: Option<String>,
    ) -> Self {
        Self::new_spawning_with_routing_and_hosting(slot_id, run_id, model, shell_pid, binding, pool, kind, None)
    }

    /// Like [`Self::new_spawning_with_routing`], but also stamps
    /// [`Self::tmux_hosted`], resolved once at the spawn decision (or read
    /// from the durable run row on re-adoption).
    #[allow(clippy::too_many_arguments)]
    pub fn new_spawning_with_routing_and_hosting(
        slot_id: u8,
        run_id: impl Into<String>,
        model: impl Into<String>,
        shell_pid: i32,
        binding: Option<WorkItemBinding>,
        pool: Option<String>,
        kind: Option<String>,
        tmux_hosted: Option<bool>,
    ) -> Self {
        let (work_item_id, work_item_name, execution_id) = match binding {
            Some(b) => (Some(b.work_item_id), Some(b.work_item_name), Some(b.execution_id)),
            None => (None, None, None),
        };
        let run_id = run_id.into();
        Self {
            slot_id,
            name: placeholder_worker_name(&run_id),
            experiments: Default::default(),
            run_id,
            model: model.into(),
            observed_model: None,
            driver: None,
            shell_pid,
            last_event_at: None,
            current_tool: None,
            last_tool_ended_at: None,
            activity: WorkerActivity::Spawning,
            live_status: None,
            live_status_at: None,
            recovery_status: None,
            recovery_resume_at: None,
            hung_since: None,
            work_item_id,
            work_item_name,
            owning_work_item_id: None,
            owning_work_item_title: None,
            work_item_short_id: None,
            product_id: None,
            product_name: None,
            pr_url: None,
            execution_id,
            pool,
            kind,
            held: false,
            wait_reason: None,
            wait_expires_at: None,
            tmux_hosted,
            conversation_feed: false,
            agent_type: None,
            review_stage: None,
            project_id: None,
            project_name: None,
            host_id: None,
            started_at: None,
            viewer_attach_error: None,
        }
    }
}

/// Topic published when any slot's [`LiveWorkerState`] changes.
/// Subscribers receive the whole snapshot via
/// [`crate::FrontendEvent::WorkerLiveStatesList`].
pub const TOPIC_WORKER_LIVE_STATES: &str = "worker.live_states";

/// The execution-identity display name used before a durable persona is
/// known. Single source of truth so callers can detect and repair it.
pub fn placeholder_worker_name(run_id: &str) -> String {
    format!("Worker {run_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_activity_round_trips_through_serde() {
        for activity in WorkerActivity::ALL {
            let json = serde_json::to_string(&activity).unwrap();
            let parsed: WorkerActivity = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, *activity);
        }
    }

    #[test]
    fn worker_activity_serializes_as_snake_case() {
        let json = serde_json::to_string(&WorkerActivity::WaitingForInput).unwrap();
        assert_eq!(json, "\"waiting_for_input\"");
    }

    #[test]
    fn only_waiting_for_input_needs_a_human() {
        for activity in WorkerActivity::ALL {
            let expected = match activity {
                WorkerActivity::WaitingForInput => true,
                WorkerActivity::Spawning
                | WorkerActivity::Working
                | WorkerActivity::WaitingOnWork
                | WorkerActivity::WaitOverdue
                | WorkerActivity::Idle
                | WorkerActivity::Errored
                | WorkerActivity::Terminated => false,
            };
            assert_eq!(activity.needs_human(), expected, "{activity:?}");
        }
        assert!(WorkerActivity::WaitingForInput.needs_human());
        assert_eq!(WorkerActivity::WaitingOnWork.as_str(), "waiting_on_work");
        assert_eq!(WorkerActivity::WaitOverdue.as_str(), "wait_overdue");
    }

    #[test]
    fn accepts_typed_input_only_when_parked_at_prompt() {
        for activity in WorkerActivity::ALL {
            let expected = match activity {
                WorkerActivity::Idle
                | WorkerActivity::WaitingForInput
                | WorkerActivity::WaitingOnWork
                | WorkerActivity::WaitOverdue => true,
                WorkerActivity::Spawning
                | WorkerActivity::Working
                | WorkerActivity::Errored
                | WorkerActivity::Terminated => false,
            };
            assert_eq!(activity.accepts_typed_input(), expected, "{activity:?}");
        }
    }

    #[test]
    fn new_spawning_sets_defaults() {
        let state = LiveWorkerState::new_spawning(3, "run-1", "claude-opus-4-7", 42, None);
        assert_eq!(state.slot_id, 3);
        assert_eq!(state.name, "Worker run-1");
        assert_eq!(state.run_id, "run-1");
        assert_eq!(state.model, "claude-opus-4-7");
        assert_eq!(state.observed_model, None);
        assert_eq!(state.shell_pid, 42);
        assert_eq!(state.activity, WorkerActivity::Spawning);
        assert!(state.current_tool.is_none());
        assert!(state.last_event_at.is_none());
        assert!(state.last_tool_ended_at.is_none());
        assert!(state.work_item_id.is_none());
        assert!(state.work_item_name.is_none());
        assert!(state.execution_id.is_none());
        assert!(state.pool.is_none());
        assert!(state.kind.is_none());
        assert!(state.live_status.is_none());
        assert!(state.live_status_at.is_none());
        assert!(state.recovery_status.is_none());
        assert!(state.recovery_resume_at.is_none());
        assert!(!state.held);
        assert!(state.wait_reason.is_none());
        assert!(state.wait_expires_at.is_none());
    }

    #[test]
    fn new_spawning_with_routing_stamps_pool_and_kind() {
        let state = LiveWorkerState::new_spawning_with_routing(
            2,
            "exec-9",
            "claude-opus-4-7",
            0,
            Some(WorkItemBinding {
                work_item_id: "task_abc".into(),
                work_item_name: "Fix fencer scraping".into(),
                execution_id: "exec-9".into(),
            }),
            Some("automation".into()),
            Some("chore_implementation".into()),
        );
        assert_eq!(state.pool.as_deref(), Some("automation"));
        assert_eq!(state.kind.as_deref(), Some("chore_implementation"));
        assert_eq!(state.work_item_id.as_deref(), Some("task_abc"));
    }

    #[test]
    fn held_defaults_false_when_key_is_absent_from_json() {
        // Decode tolerance for payloads from older engines that predate
        // the `held` field.
        let json = r#"{
            "slot_id": 1, "name": "Riker", "run_id": "run-1", "model": "opus",
            "shell_pid": 0, "last_event_at": null, "current_tool": null,
            "last_tool_ended_at": null, "activity": "idle",
            "live_status": null, "live_status_at": null
        }"#;
        let parsed: LiveWorkerState = serde_json::from_str(json).unwrap();
        assert!(!parsed.held);
    }

    #[test]
    fn new_spawning_placeholder_tracks_identity_instead_of_slot() {
        let s1 = LiveWorkerState::new_spawning(1, "r", "m", 0, None);
        assert_eq!(s1.name, "Worker r");
        let s2 = LiveWorkerState::new_spawning(2, "r", "m", 0, None);
        assert_eq!(s2.name, s1.name);
        let s8 = LiveWorkerState::new_spawning(8, "r", "m", 0, None);
        assert_eq!(s8.name, s1.name);
    }

    #[test]
    fn new_spawning_with_binding_carries_work_item_fields() {
        let state = LiveWorkerState::new_spawning(
            2,
            "exec-9",
            "claude-opus-4-7",
            0,
            Some(WorkItemBinding {
                work_item_id: "task_abc".into(),
                work_item_name: "Fix fencer scraping".into(),
                execution_id: "exec-9".into(),
            }),
        );
        assert_eq!(state.work_item_id.as_deref(), Some("task_abc"));
        assert_eq!(state.work_item_name.as_deref(), Some("Fix fencer scraping"));
        assert_eq!(state.execution_id.as_deref(), Some("exec-9"));
    }

    #[test]
    fn live_worker_state_round_trips() {
        let original = LiveWorkerState {
            slot_id: 1,
            name: "Riker".into(),
            run_id: "run-7".into(),
            model: "claude-sonnet-4-6".into(),
            observed_model: Some("claude-sonnet-4-6".into()),
            driver: Some("claude".into()),
            shell_pid: 12345,
            last_event_at: Some("2026-05-06T12:00:00Z".into()),
            current_tool: Some("Bash".into()),
            last_tool_ended_at: Some("2026-05-06T11:59:50Z".into()),
            activity: WorkerActivity::Working,
            live_status: Some("investigating why the scroll handler doesn't fire".into()),
            live_status_at: Some("2026-05-06T12:00:01Z".into()),
            recovery_status: None,
            recovery_resume_at: None,
            hung_since: None,
            work_item_id: Some("task_42".into()),
            work_item_name: Some("Fix fencer scraping".into()),
            owning_work_item_id: None,
            owning_work_item_title: None,
            work_item_short_id: Some(42),
            product_id: Some("prod_1".into()),
            product_name: Some("Boss".into()),
            pr_url: Some("https://github.com/spinyfin/mono/pull/3356".into()),
            execution_id: Some("run-7".into()),
            pool: Some("main".into()),
            kind: Some("task_implementation".into()),
            held: false,
            wait_reason: None,
            wait_expires_at: None,
            tmux_hosted: Some(true),
            conversation_feed: true,
            agent_type: Some("coding".into()),
            review_stage: None,
            project_id: Some("proj_1".into()),
            project_name: Some("Dynamic Agents pane layout".into()),
            host_id: Some("local".into()),
            started_at: Some("2026-05-06T11:58:00Z".into()),
            viewer_attach_error: Some("app refused slot 1: busy".into()),
            experiments: Default::default(),
        };
        let json = serde_json::to_string(&original).unwrap();
        let parsed: LiveWorkerState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn live_worker_state_omits_unbound_fields_when_serializing() {
        let state = LiveWorkerState::new_spawning(1, "exec-1", "claude-opus-4-7", 0, None);
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("work_item_id"), "json: {json}");
        assert!(!json.contains("work_item_name"), "json: {json}");
        assert!(!json.contains("work_item_short_id"), "json: {json}");
        assert!(!json.contains("\"product_id\""), "json: {json}");
        assert!(!json.contains("\"pr_url\""), "json: {json}");
        assert!(!json.contains("execution_id"), "json: {json}");
        assert!(!json.contains("\"pool\""), "json: {json}");
        assert!(!json.contains("\"kind\""), "json: {json}");
        assert!(
            !json.contains("observed_model"),
            "unset observed_model must be omitted: {json}"
        );
    }

    #[test]
    fn live_worker_state_always_serializes_live_status_fields() {
        // The kanban Doing-card and Agents-tab header bind to
        // `live_status` / `live_status_at` and treat "key absent" as a
        // protocol-version signal rather than a missing summary. Always
        // emitting the keys (even when `None` serializes as `null`)
        // keeps `bossctl agents list --json` self-describing — a JSON
        // consumer can distinguish "the engine doesn't ship live_status"
        // from "this worker hasn't been summarized yet".
        let state = LiveWorkerState::new_spawning(1, "exec-1", "claude-opus-4-7", 0, None);
        let json = serde_json::to_string(&state).unwrap();
        assert!(json.contains("\"live_status\":null"), "json: {json}");
        assert!(json.contains("\"live_status_at\":null"), "json: {json}");
    }

    #[test]
    fn live_worker_state_round_trip_includes_live_status_fields() {
        let original = LiveWorkerState {
            slot_id: 4,
            name: "Worf".into(),
            run_id: "run-9".into(),
            model: "claude-opus-4-7".into(),
            observed_model: None,
            driver: None,
            shell_pid: 0,
            last_event_at: Some("2026-05-06T12:00:00Z".into()),
            current_tool: None,
            last_tool_ended_at: None,
            activity: WorkerActivity::Working,
            live_status: Some("running tests after the layout fix".into()),
            live_status_at: Some("2026-05-06T12:00:30Z".into()),
            recovery_status: None,
            recovery_resume_at: None,
            hung_since: None,
            work_item_id: None,
            work_item_name: None,
            owning_work_item_id: None,
            owning_work_item_title: None,
            work_item_short_id: None,
            product_id: None,
            product_name: None,
            pr_url: None,
            execution_id: None,
            pool: None,
            kind: None,
            held: false,
            wait_reason: None,
            wait_expires_at: None,
            tmux_hosted: None,
            conversation_feed: false,
            agent_type: None,
            review_stage: None,
            project_id: None,
            project_name: None,
            host_id: None,
            started_at: None,
            viewer_attach_error: None,
            experiments: Default::default(),
        };
        let json = serde_json::to_string(&original).unwrap();
        let parsed: LiveWorkerState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, original);
        // live_status_at travels alongside live_status. Sanity-check
        // both keys are on the wire when set.
        assert!(json.contains("\"live_status\":"), "json: {json}");
        assert!(json.contains("\"live_status_at\":"), "json: {json}");
    }

    #[test]
    fn live_worker_state_decodes_payload_without_live_status_fields() {
        // Older engines (and snapshot fixtures) won't carry the new
        // fields. Decoding must succeed with both options as `None`.
        let json = r#"{
            "slot_id": 1,
            "name": "Riker",
            "run_id": "exec-1",
            "model": "claude-opus-4-7",
            "shell_pid": 0,
            "activity": "working"
        }"#;
        let parsed: LiveWorkerState = serde_json::from_str(json).unwrap();
        assert!(parsed.live_status.is_none());
        assert!(parsed.live_status_at.is_none());
        assert!(parsed.pool.is_none());
        assert!(parsed.kind.is_none());
        assert!(parsed.observed_model.is_none());
        assert!(parsed.tmux_hosted.is_none());
    }

    #[test]
    fn new_spawning_with_routing_and_hosting_stamps_tmux_hosted() {
        let state = LiveWorkerState::new_spawning_with_routing_and_hosting(
            2,
            "exec-9",
            "claude-opus-4-7",
            0,
            None,
            Some("main".into()),
            Some("task_implementation".into()),
            Some(false),
        );
        assert_eq!(state.tmux_hosted, Some(false));
    }

    #[test]
    fn live_worker_state_omits_tmux_hosted_when_unset() {
        let state = LiveWorkerState::new_spawning(1, "exec-1", "claude-opus-4-7", 0, None);
        assert!(state.tmux_hosted.is_none());
        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("tmux_hosted"), "json: {json}");
    }

    fn expected_agent_type(kind: &ExecutionKind) -> AgentType {
        match kind {
            ExecutionKind::PrReview | ExecutionKind::PrReviewGuide => AgentType::Review,
            ExecutionKind::AutomationTriage | ExecutionKind::Progression => AgentType::Automation,
            ExecutionKind::ProjectDesign | ExecutionKind::ProductDesign => AgentType::Design,
            ExecutionKind::AnswerAgent => AgentType::Answer,
            ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::CiRemediation
            | ExecutionKind::ConflictResolution => AgentType::Coding,
        }
    }

    #[test]
    fn agent_type_maps_every_execution_kind() {
        for kind in ExecutionKind::ALL {
            assert_eq!(
                AgentType::for_execution(kind, false),
                expected_agent_type(kind),
                "{kind}"
            );
        }
    }

    #[test]
    fn agent_type_automation_source_overrides_all_but_review() {
        for kind in ExecutionKind::ALL {
            let plain = expected_agent_type(kind);
            let expected = if plain == AgentType::Review {
                AgentType::Review
            } else {
                AgentType::Automation
            };
            assert_eq!(AgentType::for_execution(kind, true), expected, "{kind}");
        }
    }

    #[test]
    fn agent_type_wire_values_round_trip_and_unknown_does_not_parse() {
        for kind in ExecutionKind::ALL {
            let ty = expected_agent_type(kind);
            assert_eq!(AgentType::parse(ty.as_str()), Some(ty));
        }
        assert_eq!(AgentType::parse("hologram"), None);
    }

    #[test]
    fn metadata_fields_default_absent_and_are_omitted_from_json() {
        let state = LiveWorkerState::new_spawning(1, "exec-1", "claude-opus-4-7", 0, None);
        let json = serde_json::to_string(&state).unwrap();
        for key in [
            "agent_type",
            "review_stage",
            "project_id",
            "project_name",
            "host_id",
            "started_at",
            "product_id",
            "product_name",
            "work_item_short_id",
            "pr_url",
        ] {
            assert!(!json.contains(key), "{key} leaked into {json}");
        }
        let old: LiveWorkerState = serde_json::from_str(
            r#"{"slot_id":1,"name":"Riker","run_id":"r","model":"opus","shell_pid":0,"activity":"idle"}"#,
        )
        .unwrap();
        assert_eq!(old.agent_type, None);
        assert_eq!(old.host_id, None);
        assert_eq!(old.started_at, None);
    }

    #[test]
    fn apply_metadata_stamps_every_field() {
        let mut state = LiveWorkerState::new_spawning(1, "exec-1", "m", 0, None);
        state.apply_metadata(LiveWorkerMetadata {
            agent_type: Some("review".into()),
            review_stage: Some("consolidation".into()),
            project_id: Some("proj_9".into()),
            project_name: Some("Nine".into()),
            host_id: Some(LOCAL_HOST_ID.into()),
            started_at: Some("2026-10-09T00:00:00Z".into()),
            product_id: Some("prod_1".into()),
            product_name: Some("Boss".into()),
            owning_work_item_id: None,
            owning_work_item_title: None,
            work_item_short_id: Some(42),
            pr_url: Some("https://github.com/spinyfin/mono/pull/3356".into()),
            conversation_feed: true,
        });
        assert_eq!(state.agent_type.as_deref(), Some("review"));
        assert_eq!(state.review_stage.as_deref(), Some("consolidation"));
        assert_eq!(state.project_id.as_deref(), Some("proj_9"));
        assert_eq!(state.project_name.as_deref(), Some("Nine"));
        assert_eq!(state.host_id.as_deref(), Some("local"));
        assert_eq!(state.started_at.as_deref(), Some("2026-10-09T00:00:00Z"));
        assert_eq!(state.product_id.as_deref(), Some("prod_1"));
        assert_eq!(state.product_name.as_deref(), Some("Boss"));
        assert_eq!(state.work_item_short_id, Some(42));
        assert_eq!(
            state.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/3356")
        );
    }
}
