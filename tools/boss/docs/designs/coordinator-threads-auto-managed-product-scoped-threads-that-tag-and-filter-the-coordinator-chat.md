# Coordinator Threads: engine-inferred, product-scoped thread tags over a single coordinator chat

- Date: 2026-12-14
- Status: proposed — design for review
- Scope: `tools/boss/protocol`, `tools/boss/engine`, `tools/boss/cli`, `tools/boss/app-macos`
- Related designs: [Native SwiftUI coordinator chat panel](native-swiftui-coordinator-chat-panel.md), [Optional Codex coordinator](codex-as-an-optional-coordinator-driver.md), [Background coordinator gatekeeper](background-coordinator-gatekeeper-for-worker-questions.md), [Cut per-change file fan-out](cut-per-change-file-fan-out-in-the-boss-codebase.md), [Worker screenshot evidence attachments](worker-screenshot-evidence-attachments.md)
- Related operational contracts: [Coordinator session handoff](../coordinator-session-handoff.md), [Attention lifecycle](../attention-lifecycle.md), [BOSS_COORDINATOR.md](../../../../BOSS_COORDINATOR.md)

The central bet is that non-linear lines of inquiry in the coordinator chat are best managed as an **engine-inferred relational tagging overlay on one continuous coordinator session** — never as separate forked conversations by default, and never as manual or prompt-dependent thread bookkeeping. The engine creates, tags, updates, and resolves threads automatically from deterministic runtime signals first, using a narrow asynchronous utility-model pass only for unlinked semantic follow-ups and title polish.

## Verdict

Keep one interactive coordinator session (`boss-coordinator`) and add an engine-owned **Threads** layer stored in `WorkDb` (`state.db`), projected to the thin SwiftUI chat client over the existing `CoordinatorChat` RPC and `coordinator.chat` topic:

1. **Tagging and filtering, with an explicit future fork seam.** Every chat turn and engine notice can belong to zero, one, or multiple threads (`M:N`). A product-scoped **Threads pane** sits at the top of `CoordinatorChatPanel`; message cards render clickable thread badges; clicking a thread row or badge filters the chat timeline to that thread while preserving unfiltered scroll position. `coordinator_threads` reserves `session_mode = 'tagged' | 'forked'` and `fork_generation_id` so optional fork-backed threads can be added later without schema or UI churn.
2. **Engine-first creation and attribution (zero routine model bookkeeping).** Tier 1 deterministic signals synchronously create or attach threads whenever a root turn spawns a background subagent, kicks off an active project/task/chore (`CreateProject`, `RequestExecution`, or single `autostart = true` `CreateTask`), mentions an unambiguous work-item selector, or is sent while a thread filter is active in the UI. Multi-item batch filings and unstarted (`autostart = false`) chores record latent turn anchors without cluttering the pane, promoting into a thread only if followed up on or blocked. Tier 2 runs a detached `UtilityTask::CoordinatorThread` (Haiku) classifier only on unlinked human turns to detect semantic follow-ups on earlier one-shot turns (retroactively tagging the prior messages) and polish generic titles. Tier 3 exposes `boss coordinator thread` for coordinator read awareness and explicit overrides.
3. **Cross-generation durability and zero-token work-item completions.** Because chat transcripts live in per-generation `<state_root>/coordinator-chat/<generation_id>/` JSONL files while tracked work outlives coordinator restarts and Claude/Codex switches, thread state lives in `WorkDb` and references chat items by `(generation_id, item_id)`. When a tracked work item finishes (`done` / `cancelled`) or opens a human `OperatorQuestion`, the engine appends a concise, linkified `ChatService::append_notice` item tagged to the thread — burning zero interactive coordinator tokens.
4. **Two-step resolution and configurable inactivity expiry.** Asynchronous completions enter `reported` (`"Result ready"` / `"Done"`) rather than vanishing mid-turn while the repo owner is looking elsewhere; they auto-resolve to `resolved` once viewed and the owner moves on (or 15 minutes after viewing), while stalled threads expire after a configurable inactivity window (`coordinator.thread_inactivity_hours`, default `72` hours). Closed and expired threads remain searchable and filterable from a `"Closed"` affordance in the pane.
5. **Runtime kill switches.** Ships live behind default-on `coordinator_threads` (master emergency off switch) and default-on `coordinator_thread_followup_classifier` (isolating Tier 2 utility-model calls). Seven PR-sized tasks deliver a compact deterministic v1 slice in the first four PRs, followed by the CLI/brief surface, semantic follow-up detection, and automatic resolution/expiry tuning.

## Codebase baseline and findings

Inspecting the repository at HEAD surfaced five structural facts — including two places where no prior decision existed — that directly constrain the design:

1. **Chat messages live in generation-scoped JSONL files, whereas work items live in SQLite `WorkDb`.** `ConversationReducer` (`tools/boss/engine/coordinator-chat/src/reducer.rs`) deterministically reduces `<state_root>/coordinator-chat/<generation_id>/wire.jsonl` and `intent.jsonl` (`retention.rs`) into `CoordinatorChatItem` records (`id`s such as `user-<seq>`, `msg-<seq>`, `tool-<seq>`, `agent-<seq>`, `peer-<seq>`, `turn-<seq>`, `notice-<seq>`). Non-live generations are pruned at 14 days or 256 MiB (`DEFAULT_MAX_AGE`, `DEFAULT_MAX_TOTAL_BYTES`). Meanwhile, tasks, chores, and projects live in `WorkDb` (`state.db`) and routinely span multiple coordinator generations across auto-upgrades, size rotations, crashes, and Claude-to-Codex switches. No prior design bridged generation-local chat item IDs with cross-generation work lifecycles.
2. **`PeerClass::Coordinator` RPCs have no turn correlation today, and OS PID ancestry alone cannot separate root turns from background subagents.** `ServerState::classify_peer` (`tools/boss/engine/app/src/app/trust.rs`) identifies calls descending from `current_boss_pid()` as `PeerClass::Coordinator`. However, both Claude Code (`claude-agent-acp`) and Codex (`codex-acp`) host background subagents inside the same runtime process tree, so a `Bash` subprocess launched by a background research subagent shares OS ancestry with `current_boss_pid()`. By contrast, in the ACP wire stream (`tools/boss/engine/coordinator-chat/src/reducer/agents.rs`), every subagent tool call is explicitly attributed (`tool.agent_session_id == Some(subagent_session_id)`), whereas root-turn tool calls have `tool.agent_session_id == None` and `tool.parent_tool_call_id == None`. Joining `PeerClass::Coordinator` RPC observations against active root-session `Execute` tool calls cleanly separates root-turn filings/queries from concurrent background-subagent reads on both drivers.
3. **Work-item completions do not currently emit anything into coordinator chat.** Background subagent completions already open an autonomous turn (`CoordinatorChatTurnOrigin::TaskNotification` or `Peer` in `reducer.rs` and `CoordinatorChatTurnSource.swift`), which the coordinator summarizes in chat. By contrast, when a `task`, `chore`, or `project` finishes in `WorkDb` (`handler_helpers.rs:publish_work_invalidation` and `broker_publisher.rs:publish_classified_work_item_changed`), nothing is posted to `ChatService`. Notably, `ChatService::append_notice` (`tools/boss/engine/coordinator-chat/src/service.rs`) already exists to write durable `IntentRecordKind::Notice` items into `intent.jsonl` and push them on `TOPIC_COORDINATOR_CHAT` without invoking the model.
4. **The engine already tracks the app's active product chooser in memory.** `ServerState::selected_product_state` (`tools/boss/engine/app/src/app/selected_product.rs`) receives `ReportSelectedProduct` from `ChatViewModel` on every product switch and reconnect, tagged by `session_id` so stale selections never outlive a disconnected app.
5. **Top-level RPC fan-out is expensive, whereas `CoordinatorChatOperation` and `CoordinatorChatTopicUpdate` are multiplexed.** Per `BOSS_COORDINATOR.md`, adding a new top-level `FrontendRequest` or `FrontendEvent` touches ~12–15 files across exhaustive match tables. Extending the existing app-only `FrontendRequest::CoordinatorChat` (`tools/boss/protocol/src/wire/coordinator_chat.rs`) and `TOPIC_COORDINATOR_CHAT` avoids that fan-out completely for app operations; only the CLI needs one consolidated `FrontendRequest::CoordinatorThreads` verb under `boss coordinator` (`tools/boss/cli/src/coordinator.rs`).

## Goals

- Help the repo owner track and reorient on interleaved lines of inquiry in the linear coordinator chat without manual thread creation, naming, or cleanup.
- Render an active-product-scoped **Threads pane** at the top of the coordinator chat panel (`ContentView.workBossPanel` / `CoordinatorChatPanel`), switching automatically when `ChatViewModel.selectedProduct` changes and collapsing cleanly when no threads exist.
- Tag owner messages, coordinator replies, background-agent activity/reports, and engine completion notices with zero, one, or multiple threads (`M:N`), and allow one-click filtering of the chat timeline to a single thread and back to the full timeline.
- Create threads automatically and conservatively on two triggers — (1) turns that spawn a background subagent or kick off an active task/chore/project, and (2) follow-ups on earlier one-shot Q&A or batch/queued filings (retroactively attaching the earlier messages) — while leaving standalone one-off Q&A untagged.
- Link threads durably to work items (normalized to task revision-chain roots and parent projects) and background subagents so asynchronous completions and `Needs Attention` transitions land tagged in their thread and update its live status line.
- Manage thread lifecycle automatically: transition finished-and-reported threads out of the active pane once seen and moved on from, support manual one-click close, expire inactive threads after a configurable timeout (`coordinator.thread_inactivity_hours`), and keep closed/expired threads searchable and filterable.
- Keep all thread state, inference, and reconciliation in the engine (`WorkDb` + `engine/app`), leaving the macOS app a pure presentation client and giving the interactive coordinator session read/override visibility via `boss coordinator thread` and its session-start brief.
- Keep the data model and wire contract open to an optional per-thread forked conversation mode in the future without implementing session forking now.

## Non-goals

- **Forked per-thread coordinator sessions in v1.** Clicking a thread filters the single coordinator conversation; it does not switch ACP sessions or fork model context.
- **Terminal-backend (`Ghostty`) threads UI.** Like permission cards, collapsible tool rows, and clickable work-item links, the Threads pane and inline message badges belong to the native SwiftUI coordinator chat panel (`CoordinatorChatPanel`). Engine-side thread tracking and `boss coordinator thread` CLI remain functional regardless of UI attachment.
- **Manual thread-management workflows as a required user habit.** No "New Thread" modal is required to talk to the coordinator; every common path works without human or model ceremony.
- **Routing `boss-bg-coordinator` (gatekeeper) traffic into interactive threads.** Per the [background coordinator design](background-coordinator-gatekeeper-for-worker-questions.md), unattended worker-question triage never posts messages into the interactive coordinator chat. Threads only reflect human-facing `Needs Attention` states (`operator_questions.status = 'open'`) on work items already tracked by an interactive thread.
- **Replacing Kanban or the Notifications window.** Threads reorient the owner inside the coordinator conversation and link out to Kanban cards via `RevealWorkItem`; board columns and `Needs Attention` cards remain the system of record for work execution and human decisions.
- **Waking the interactive coordinator LLM on every worker PR merge.** Work-item completion notices use `ChatService::append_notice` (zero model tokens); the model takes a turn only if the owner replies.

## Alternatives considered

### 1. Conversation topology: separate forked ACP sessions per thread vs. single-session relational tagging

- **Alternative 1A — Fork a separate ACP coordinator session per thread.** Clicking a thread switches the composer and transcript to that thread's dedicated `claude` / `codex` session (via ACP `session/resume` or fork).
- **Why not chosen:**
  1. Explicitly rejected as the default by the repo owner, who wants one linear chat rather than switching between separate conversations.
  2. Breaks cross-thread situational awareness: an operational constraint stated while discussing one thread (for example, _"greyarea CI host is down; do not attribute failures to it"_) would be absent from sibling forked sessions unless synchronized via a multi-writer `coordinator.handoff`, which Boss already rejected in the background-coordinator design due to whole-document clobber races.
  3. Multiplies live adapter/CLI subprocesses and ~30k–35k-token prompt-cache writes per open thread, and structurally cannot represent a single message that compares or updates two threads (`M:N`).
  - _Precedent check:_ Cube workers and `boss-bg-coordinator` run isolated sessions because workers mutate separate checkouts and `boss-bg-coordinator` ingests untrusted worker prose that must be isolated from human chat. Interactive threads are one trusted human conversing with one coordinator.
  - _Preserving future fork optionality:_ `coordinator_threads` includes `session_mode TEXT NOT NULL DEFAULT 'tagged'` and nullable `fork_generation_id TEXT`, and `coordinator_thread_items` already keys items by `(generation_id, item_id)`. A future opt-in forked thread can bind its own `Generation` directory and `ChatService` without changing the table keys, Threads pane, or filter model.

### 2. Attribution authority: coordinator-model CLI bookkeeping vs. LLM-only classifier vs. deterministic engine signals + narrow `UtilityModel` follow-up pass + CLI escape hatch

- **Alternative 2A — Model-only CLI bookkeeping (`boss coordinator thread tag` called by the coordinator on turns).**
  - **Why not chosen:** Prompt-enforced bookkeeping drifts under context pressure and compaction (the same failure mode that required replacing text completion markers with typed `boss propose` gates and tracking handoff staleness by spawn token). Adding a mandatory `Bash` tool call to routine turns also adds ~1–3 seconds of latency and extra tool rows to chat, and cannot tag asynchronous work-item completions that happen while the coordinator is idle.
  - _Precedent check:_ `boss handoff write` is model-authored because distilling operator-stated world prohibitions requires semantic judgment over prose; observing that a turn spawned `subagentSessionId` or called `CreateTask` is a structural fact the engine already witnesses directly.
- **Alternative 2B — Pure `UtilityModel` LLM classification on every turn (no deterministic engine signals).**
  - **Why not chosen:** Interactive Claude Code runs on the owner's subscription login even when no separate `UtilityModel` API key (`ANTHROPIC_API_KEY`) is configured; making every thread creation depend on an external Haiku call would break thread creation whenever utility credentials are absent or rate-limited, while paying API latency to rediscover IDs (`subagentSessionId`, `task_...`) the engine already holds in memory.
- **Chosen — Three-tier engine-owned attribution (deterministic primary, `UtilityModel` for unlinked semantic follow-ups, CLI for coordinator visibility and explicit overrides).** Deterministic signals handle subagent spawns/reports, work-item kickoffs, explicit short-id references, and sends inside an active UI filter synchronously at zero token cost; detached `UtilityTask::CoordinatorThread` runs only on unlinked human turns to catch natural-language Trigger-2 follow-ups and polish generic titles; `boss coordinator thread` lets the coordinator read active threads and apply explicit user-requested edits.

### 3. Thread storage: per-generation `intent.jsonl` vs. Swift app state vs. engine `WorkDb`

- **Alternative 3A — Persist thread events in `<generation_id>/intent.jsonl` inside `engine/coordinator-chat`.**
  - **Why not chosen:** Each coordinator restart, auto-upgrade, size rotation, or driver switch creates a new `generation_id`, and old generations are deleted after 14 days or 256 MiB (`retention.rs`). Storing thread state inside one generation's log would split or orphan threads tracking multi-day projects across restarts and would couple the pure `ConversationReducer` crate to `WorkDb` work-item state.
  - _Precedent check:_ `intent.jsonl` rightly owns prompt-queue state and `append_notice` records because those bind to one ACP generation's wire sequence; threads bind to product work items across generations.
- **Alternative 3B — Infer and store threads in `app-macos` (`UserDefaults` or local Swift storage).**
  - **Why not chosen:** Violates the thin-client architecture, blinds `boss coordinator thread` CLI and session-start briefs to thread state, and misses RPC/turn correlations whenever the macOS app window is closed while `tmux` sessions continue running.
- **Chosen — Persist threads, product memberships, entity links, item tags, and recent turn anchors in `WorkDb` (`state.db`), referencing chat items by `(generation_id, item_id)`.** `ConversationReducer` remains pure and SQLite-free; `WorkDb` joins threads cleanly to `products`, `tasks`, `projects`, and `operator_questions`.

### 4. Work-item completion delivery: waking the coordinator via `session/prompt` vs. tagged `ChatService::append_notice`

- **Alternative 4A — Enqueue an engine `session/prompt` (`ChatDelivery`) whenever a tracked work item finishes so the coordinator announces it in prose.**
  - **Why not chosen:** Every merged chore or finished task would burn a full interactive coordinator turn (~30k–200k cached input tokens on Opus or GPT) and occupy the single-flight `TurnQueue` ahead of live owner messages just to paraphrase structured facts (`PR #N merged`, `doc_path`) already stored in `WorkDb`.
  - _Precedent check:_ Handoff reset prompts and authorization redeliveries use `ChatDelivery` because the model _must_ run `boss handoff write` or ingest a session secret; background subagents wake the model via `TaskNotification` because only the model can synthesize raw subagent research. A completed `WorkDb` item needs no model synthesis until the owner asks a follow-up.
- **Chosen — Emit a concise, linkified `CoordinatorChatNoticeItem` via `ChatService::append_notice` and tag it to the thread.** Zero model tokens, zero `TurnQueue` blocking, durable in `intent.jsonl`, and clickable via `CoordinatorChatLinks`.

## Chosen approach

### Architecture and invariants

```text
SwiftUI CoordinatorChatPanel (app-macos: thin view + filter state)
  ├─ CoordinatorThreadsPane (scoped to selectedProduct; active + Closed search)
  └─ Tagged transcript rows + sticky filter bar + composer (sends active_thread_id)
          │  FrontendRequest::CoordinatorChat + TOPIC_COORDINATOR_CHAT
          ▼
Engine Thread Reconciler (engine/app/src/app/coordinator_threads.rs)
  ├─ Tier 1 (sync): subagent spawn/report, root-turn Coordinator RPCs,
  │                 short-id mentions, active UI filter, WorkDb item transitions
  ├─ Tier 2 (detached async): UtilityTask::CoordinatorThread (Haiku)
  │                 on unlinked human turns → Trigger-2 promotion & title polish
  └─ Tier 3 (CLI): `boss coordinator thread` + session-start brief section
          │
          ├──► WorkDb (`state.db`): coordinator_threads, _products, _links, _items, _turn_anchors
          └──► ChatService (`intent.jsonl` / `wire.jsonl`): pure turn spans + `append_notice`
```

Load-bearing invariants (stated on the properties that matter downstream):

1. **Single-conversation continuity with zero hidden messages.** Every item ever produced in the interactive coordinator remains in the unfiltered chat timeline in chronological order; thread assignment only attaches metadata badges and enables subset filtering, never mutating or hiding messages from the unfiltered view.
2. **A message sent while viewing a thread filter never disappears from that filter.** Whenever the owner submits a prompt while `active_thread_id` is selected in the UI, the resulting turn (its pending outgoing row, operator message, streaming delta, tool calls, and coordinator reply) is deterministically tagged with `active_thread_id` before any asynchronous classifier runs.
3. **Subagent background CLI reads never cross-contaminate foreground turns.** Only RPCs matched to a root-turn `Execute` tool call (`agent_session_id == None && parent_tool_call_id == None`) or carrying explicit turn attribution can tag the active foreground turn; background-subagent tool traffic remains confined to that subagent's own session ID.
4. **Work-item tracking follows lineage roots, not transient child executions.** Linking a task or chore normalizes through `parent_task_id` to its revision-chain root so automated review/CI revisions update the existing thread rather than opening new threads; linking a project aggregates its design task and auto-populated child tasks onto the project's thread unless the owner explicitly initiates a separate inquiry on a specific child task.
5. **Asynchronous results never auto-close before the owner has a chance to reorient.** No thread created to await asynchronous work (background subagent or tracked work item) may transition automatically from `active` to `resolved` in the same step that delivers its completion report; it enters `reported` first and resolves only after the report is seen and the owner moves on (or after the post-view settle window or inactivity expiry).
6. **Hidden permission stalls are impossible under an active filter.** Because the underlying `ChatService` turn queue is single-flight across the whole session, if a turn outside the active thread filter enters `WaitingForPermission`, the chat panel renders an explicit jump-to-permission banner above the composer so the session cannot stall invisibly.

### Data model in `WorkDb`

One independent UTC migration (`YYYYMMDD_HHMM_coordinator_threads` in `tools/boss/engine/work-db/src/schema_migration_registry.rs`, `legacy_version: None`) adds five tables:

```sql
CREATE TABLE coordinator_threads (
    id                  TEXT PRIMARY KEY,              -- 'thr_<hex>'
    primary_product_id  TEXT NOT NULL REFERENCES products(id),
    product_source      TEXT NOT NULL,                 -- 'explicit' | 'ambient_selection'
    title               TEXT NOT NULL,
    title_source        TEXT NOT NULL,                 -- 'seed' | 'work_item' | 'utility_refined' | 'manual'
    status_line         TEXT NOT NULL DEFAULT '',
    status              TEXT NOT NULL,                 -- 'active' | 'reported' | 'resolved' | 'closed' | 'expired'
    creation_trigger    TEXT NOT NULL,                 -- 'subagent' | 'work_item' | 'followup' | 'manual'
    session_mode        TEXT NOT NULL DEFAULT 'tagged',-- reserved: 'tagged' | 'forked'
    fork_generation_id  TEXT,                          -- NULL in v1; reserved for optional fork mode
    pending_notice_text TEXT,                          -- queued notice if ChatService was detached at completion
    created_at          INTEGER NOT NULL,              -- Unix epoch ms
    updated_at          INTEGER NOT NULL,
    last_activity_at    INTEGER NOT NULL,              -- chat turn or linked work-item progress (ms)
    reported_at         INTEGER,                       -- when all tracked work finished & reported (ms)
    last_seen_at        INTEGER,                       -- latest owner view timestamp reported by app (ms)
    unrelated_turns_since_report INTEGER NOT NULL DEFAULT 0,
    closed_at           INTEGER,
    close_reason        TEXT                           -- 'work_completed' | 'question_answered' | 'manual' | 'inactivity_expired'
);

CREATE TABLE coordinator_thread_products (
    thread_id   TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
    product_id  TEXT NOT NULL REFERENCES products(id),
    added_at    INTEGER NOT NULL,
    PRIMARY KEY (thread_id, product_id)
);
CREATE INDEX idx_coord_thread_products_by_product
    ON coordinator_thread_products(product_id, thread_id);

CREATE TABLE coordinator_thread_links (
    thread_id    TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
    target_kind  TEXT NOT NULL,                        -- 'work_item' | 'subagent'
    target_id    TEXT NOT NULL,                        -- canonical task_/proj_ id, or '<gen_id>:<subagent_session_id>'
    product_id   TEXT,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (thread_id, target_kind, target_id)
);
CREATE INDEX idx_coord_thread_links_by_target
    ON coordinator_thread_links(target_kind, target_id);

CREATE TABLE coordinator_thread_items (
    thread_id      TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
    generation_id  TEXT NOT NULL,
    item_id        TEXT NOT NULL,                      -- matches CoordinatorChatItem.id
    turn_id        TEXT,                               -- '<gen_id>:turn:<start_seq>'
    item_seq       INTEGER NOT NULL,
    tag_source     TEXT NOT NULL,                      -- 'engine_subagent' | 'engine_work_item' | 'engine_selector' | 'active_filter' | 'utility_followup' | 'cli_manual'
    created_at     INTEGER NOT NULL,
    PRIMARY KEY (thread_id, generation_id, item_id)
);
CREATE INDEX idx_coord_thread_items_by_gen_item
    ON coordinator_thread_items(generation_id, item_id);
CREATE INDEX idx_coord_thread_items_by_thread_seq
    ON coordinator_thread_items(thread_id, generation_id, item_seq);

CREATE TABLE coordinator_turn_anchors (
    generation_id          TEXT NOT NULL,
    turn_id                TEXT NOT NULL,
    start_seq              INTEGER NOT NULL,
    end_seq                INTEGER NOT NULL,
    product_id             TEXT,
    item_ids_json          TEXT NOT NULL,              -- JSON array of CoordinatorChatItem.id in this turn
    latent_work_items_json TEXT NOT NULL DEFAULT '[]', -- unpromoted batch/queued work_item_ids from this turn
    owner_excerpt          TEXT NOT NULL DEFAULT '',   -- redacted, bounded (<= 400 chars)
    reply_excerpt          TEXT NOT NULL DEFAULT '',   -- redacted, bounded (<= 400 chars)
    created_at             INTEGER NOT NULL,
    PRIMARY KEY (generation_id, turn_id)
);
CREATE INDEX idx_coord_turn_anchors_created ON coordinator_turn_anchors(created_at);
```

When `GenerationStore::prune` (`tools/boss/engine/coordinator-chat/src/retention.rs`) removes an aged-out non-live generation directory, a companion `WorkDb::prune_coordinator_thread_generation(&generation_id)` deletes matching `coordinator_turn_anchors` and `coordinator_thread_items` rows for that generation while retaining `coordinator_threads` and `coordinator_thread_links`.

### Thread creation and membership rules (three-tier pipeline)

#### Turn spans in `engine/coordinator-chat`

`ConversationReducer` stays free of SQLite dependencies and exposes a pure `TurnSpan` projection over its items:

- **Operator turn (`<gen>:turn:<prompt_seq>`):** opens on `CoordinatorChatMessageItem { role: Operator }` (carrying any `active_thread_id` recorded in `IntentLog` at `Send` time), collects every root item (`Thought`, `ToolCall` with `agent_session_id == None`, `Agent` spawn card, `PermissionRequest`, `Coordinator` `Message`) up to and including its closing `TurnBoundary`.
- **Autonomous subagent turn (`<gen>:turn:<boundary_or_peer_seq>`):** opens on an incoming root `Peer` message or `TurnBoundary { origin: TaskNotification | Peer }`, carrying the resolved `subagent_session_id` (matched from `senderSessionId`, `agentId`, `<task-id>`, or `<tool-use-id>`), and collects all root items through turn end.
- **Standalone notice (`<gen>:notice:<seq>`):** single `CoordinatorChatItemKind::Notice` appended via `ChatService::append_notice`.

Tagging a `TurnSpan` with `thread_id` inserts `coordinator_thread_items` rows for every visible root item in that span so filtering to `thread_id` displays a complete, coherent exchange (prompt, tool/agent rows, and answer). A turn that bridges two threads receives rows for both `thread_id`s (`M:N`).

#### Tier 1: Deterministic engine signals (synchronous, zero LLM cost)

1. **Active UI filter (`tag_source = 'active_filter'`):** If `CoordinatorChatOperation::Send` carried `active_thread_id: Some(tid)`, the turn attaches immediately to `tid` (reopening `tid` to `active` if the owner replied while viewing a closed/reported thread).
2. **Subagent spawn & completion (`tag_source = 'engine_subagent'`):**
   - When a root turn spawns one or more background subagents (`CoordinatorChatItemKind::Agent` with `launch_mode != Foreground`, or a background `Agent` / `Task` / `spawn_agent` tool call), if the turn already belongs to thread(s) `T`, each `<gen>:<subagent_session_id>` is linked to `T` in `coordinator_thread_links`. Otherwise, **Trigger 1a fires**: the engine creates a new `active` thread (`creation_trigger = 'subagent'`), links the subagent(s), and tags the turn.
   - Multiple subagents spawned in **one** root turn to investigate facets of one question link to **one** thread (preventing 3-agent parallel research fan-outs from cluttering the pane with 3 duplicate threads).
   - When an autonomous turn arrives for `<gen>:<subagent_session_id>`, `coordinator_thread_links` resolves its `thread_id` deterministically and tags the entire reporting turn.
3. **Explicit work-item selector mentions (`tag_source = 'engine_selector'`):**
   - Using the same markdown-aware short-id scanner as `CoordinatorChatLinks` (`slug/T<n>`, `slug/P<n>`, bare `T<n>`/`P<n>`, and `task_...`/`proj_...`), the engine resolves unambiguous selectors in the operator prompt and coordinator reply against `WorkDb` (normalizing revisions to chain roots).
   - Matching an existing thread attaches (and if `resolved`/`expired`, reopens) that thread. Matching a `work_item_id` recorded in `coordinator_turn_anchors.latent_work_items_json` from an earlier unthreaded turn **promotes that latent anchor into a thread (Trigger 2)** and retroactively tags the earlier filing turn plus the current turn.
4. **Root-turn `PeerClass::Coordinator` RPC correlation (`tag_source = 'engine_work_item'`):**
   - `ServerState` records a bounded in-memory ring of `PeerClass::Coordinator` work-item RPCs (`CreateProject`, `CreateTask`, `UpdateWorkItem`, `SetProjectDesignDoc`, `RequestExecution`, `GetTask`, `GetProject`, `RevealWorkItem`, `SendProbe`, `StopAgent`).
   - As root `Execute` tool calls (`agent_session_id == None`) settle, RPCs executed within the root turn whose target ID or short ID appears in the root tool call's command/output are attributed to the turn:
     - **Single active kickoff (`CreateProject`, `RequestExecution` / `bossctl work start`, or a single root `CreateTask` with `autostart = true`):** links to the turn's existing thread if one is already attached (seamlessly connecting a finished subagent investigation to the chore filed from its findings!), or **creates a new `active` thread immediately (Trigger 1b)**.
     - **Batch filing (`>= 2` distinct root tasks/chores created in one turn with no shared project) or queued-only filing (`autostart = false` with no `RequestExecution` in the turn):** records the created IDs in `coordinator_turn_anchors.latent_work_items_json` **without** creating visible threads yet. If the owner later follows up on one of them (or if one is later started and hits an open human `OperatorQuestion`), only that item promotes into a thread with the original filing turn attached — directly satisfying the batch-chore requirement without over-creating threads.

#### Tier 2: Detached `UtilityModel` follow-up classifier (`UtilityTask::CoordinatorThread`)

When a human-initiated root turn completes with **no thread attached by Tier 1** (and `coordinator_thread_followup_classifier` is enabled), the engine spawns a detached background task calling `UtilityTask::CoordinatorThread` (default model `claude-haiku-4-5-20251001`, override `BOSS_UTILITY_MODEL_COORDINATOR_THREAD`, 250 max output tokens, dedicated `tools/boss/engine/coordinator-thread-classifier` crate):

- **Prompt inputs (nonce-fenced as untrusted data):**
  1. Current turn's redacted owner prompt, tool titles, and coordinator reply excerpt.
  2. Open (`active`, `reported`) and recently closed (last 7 days) threads (`id`, `products`, `title`, `status_line`, linked item titles).
  3. Last 15 unthreaded `coordinator_turn_anchors` from the current 14-day window (`turn_id`, `product_id`, `owner_excerpt`, `reply_excerpt`, `latent_work_items` with titles).
- **Allowed structured outcomes (requiring `confidence >= 0.75` to act; defaults to `none`):**
  - `none` — standalone one-off Q&A; remains unthreaded in `coordinator_turn_anchors` in case a later turn follows up on it.
  - `attach_existing { thread_ids }` — tags the completed turn onto existing thread(s) (e.g., _"Yes, go ahead with option B"_ answering an open thread without repeating a task ID) and pushes a `CoordinatorChatTopicUpdate::Threads` tag update.
  - `promote_prior_turns { prior_turn_ids, linked_work_item_ids, product_id, title, status_line }` — **Trigger 2**: creates a new thread (`creation_trigger = 'followup'`), retroactively tags `prior_turn_ids` plus the current turn (`tag_source = 'utility_followup'`), links any matched latent work item, and pushes the new thread and retroactive tags live to the app.
- **One-time title refinement:** When Tier 1 creates a `subagent` thread whose deterministic seed title came from a generic label (`"Agent"`, `"Explore"`, or a truncated raw question), the same utility helper runs once to refine `title` into a 3–6 word noun phrase (`title_source = 'utility_refined'`). If `UtilityModel` credentials are absent or the call fails, the deterministic seed title stands and Tier 1 behavior is unaffected.

### Thread naming, live status line, and product scoping

- **Title stability (`title`, <= 48 chars):**
  - Seeded synchronously at creation: work item `name` (`title_source = 'work_item'`), subagent `name` or first clause of prompt (`title_source = 'seed'`), classifier noun phrase (`'utility_refined'`), or CLI argument (`'manual'`).
  - Once `title_source` is `'work_item'`, `'utility_refined'`, or `'manual'`, automatic turns **never rename the thread**, preserving stable spatial and lexical recognition (`"the Bedrock thread"`). Only `boss coordinator thread rename` overwrites a settled title.
- **Live status line (`status_line`, <= 80 chars):**
  - **Precedence 1 — Open human blocker:** `"Needs attention · <short-id> question open"`.
  - **Precedence 2 — Running subagents:** `"Agent running · <agent.name>"` (or `"N agents running"`).
  - **Precedence 3 — Live linked work items (derived deterministically from `WorkDb` on board invalidation):**
    - Task/chore: `"Queued"`, `"Running · <live_status or driver>"`, `"In review · PR #<n>"`, `"Merging · PR #<n>"`, `"Done · PR #<n> merged"` (or `"Done · <doc_path>"`), `"Cancelled"`.
    - Project: `"Design running"`, `"Design in review · PR #<n>"`, `"Active · <done>/<total> tasks done (<active> running)"`, `"Done · <total>/<total> tasks complete"`.
    - Multiple linked root items: `"<open_count> active · <done_count> done"` (naming the sole active item when `open_count == 1`).
  - **Precedence 4 — Conversational / post-subagent report:** concise 1-line outcome summary from the latest coordinator reply on the thread (e.g., `"Result reported in chat"`, `"Answered"`).
- **Product scoping and cross-product threads:**
  - Every work item linked to a thread inserts its `product_id` into `coordinator_thread_products`. A cross-repo line of inquiry (for instance, a `Boss` / `checkleft` change paired with a `flunge` rollout chore) therefore carries **both** products in `coordinator_thread_products`, renders in the Threads pane under **either** active product with a secondary `+ <other-slug>` badge, and shares one unified lifecycle.
  - Subagent or pure Q&A threads with no work item yet take an explicit product mentioned in the turn (`product_source = 'explicit'`), falling back to `ServerState::selected_product_state()` at turn start (`product_source = 'ambient_selection'`). If an `'ambient_selection'` thread later links its first work item in product `P2` (with zero items in `P1`), it re-homes `primary_product_id` and `coordinator_thread_products` to `P2` so an incidental board selection at question time does not strand the thread in the wrong product.
  - **Product switch behavior in the app:** Switching `ChatViewModel.selectedProduct` immediately swaps the Threads pane to `coordinator_thread_products` matching the newly selected product. If `activeFilterThreadID` is currently set to a thread that also belongs to the new product, the filter stays active; otherwise `activeFilterThreadID` clears automatically so the chat is never stranded filtering on a thread hidden from the current product's pane.

### Managed lifecycle, concrete resolution rules, and inactivity expiry

Thread `status` follows a five-state machine: `active`, `reported`, `resolved`, `closed`, `expired`. Only `active` and `reported` threads appear in the primary Threads pane; `resolved`, `closed`, and `expired` threads move out of the primary pane into the searchable `"Closed"` drawer.

| Creation trigger                          | Stays `active` while…                                                                                                                                                          | Enters `reported` when…                                                                                                                                                                                                            | Auto-closes to `resolved` when…                                                                                                                                                                                                                                                                             |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1a. Background subagent (`subagent`)**  | Any linked subagent is `Running`, its completion turn is still in flight, or a work item subsequently linked to this thread is non-terminal.                                   | All linked subagents are terminal (`Completed` / `Failed` / `Stopped`), the coordinator's reporting turn has completed, and no non-terminal work item is linked (`reported_at = now`).                                             | The app has reported `last_seen_at >= reported_at` (owner viewed the chat or filtered the thread after the report landed) **and** either (a) the owner sends 1 subsequent turn not tagged to this thread ("moved on") or (b) **15 minutes** elapse after `last_seen_at` with no new activity on the thread. |
| **1b. Tracked work item (`work_item`)**   | Any linked task/chore (via chain root) or project has non-terminal `WorkDb` status (`todo`, `active`, `blocked`, `in_review`).                                                 | Every linked work item reaches terminal status (`done`, `cancelled`, `archived`, `deleted`) and its tagged `ChatService::append_notice` completion line (or coordinator turn reporting it) has been emitted (`reported_at = now`). | Same "seen + moved on" rule: `last_seen_at >= reported_at` **and** either 1 subsequent unrelated owner turn or **15 minutes** post-view quiet time.                                                                                                                                                         |
| **2. Follow-up on one-shot (`followup`)** | If linked to a non-terminal work item or running subagent, follows **1a / 1b**. If purely conversational Q&A: during the open turn (or while a permission request is pending). | At the end of the coordinator's answer turn when no subagent is running and no non-terminal work item is linked (`reported_at = now`, `last_seen_at = now` since the owner just asked synchronously).                              | Owner sends **2 consecutive subsequent turns** not tagged to this thread ("question answered and owner moved on"), **or** **2 hours** of quiet time elapse on the thread without follow-up.                                                                                                                 |

Additional lifecycle rules:

- **Manual close and reopen:** Clicking `×` on a thread row (or `boss coordinator thread close <id>`) immediately sets `status = 'closed'`, `close_reason = 'manual'`, `closed_at = now` (and clears `activeFilterThreadID` if that thread was being filtered). A manually closed thread is **not** automatically reopened by passive background work-item status churn; it reopens only on explicit `"Reopen"` in UI/CLI or if the owner explicitly sends a new turn while filtering/referencing it.
- **Reply reactivation:** Any new owner turn tagged to a `reported`, `resolved`, or `expired` thread transitions it back to `active`, clears `reported_at` / `closed_at`, and resets `unrelated_turns_since_report = 0`.
- **Configurable inactivity expiry (`expired`):** Registered integer setting `coordinator.thread_inactivity_hours` (`IntSettingSpec` in `tools/boss/engine/settings/src/lib.rs`, default `72` [3 days], `min: 1`, `max: 720` [30 days], exposed in `SettingsView.swift` under Coordinator settings). `last_activity_at` updates on both tagged chat turns **and** execution/PR progress of linked work items (so an actively executing multi-day project never expires mid-build while workers are landing PRs). A lightweight periodic sweep (`thread_lifecycle_sweep`, running every 60 seconds on `spawn_sweep_loop`) transitions any `active` or `reported` thread with `now - last_activity_at >= thread_inactivity_hours` (and post-view settle deadlines) to `expired` (`close_reason = 'inactivity_expired'`) or `resolved`, publishing a `CoordinatorChatTopicUpdate::Threads` update.

### Coordinator CLI surface and session awareness

To keep app-only `CoordinatorChat` strictly isolated while letting the interactive coordinator inspect and reference threads (`"this is on the Bedrock thread"`), add one multiplexed RPC `FrontendRequest::CoordinatorThreads { operation }` / `FrontendEvent::CoordinatorThreadsResult` (allowed for `PeerClass::Coordinator` and human terminal `PeerClass::Other`; refused to `Worker`, `Progression`, and `BackgroundCoordinator`) backing `boss coordinator thread` in `tools/boss/cli/src/coordinator.rs`:

- `boss coordinator thread list [--product <selector>] [--all-products] [--include-closed] [--search <text>] [--json]` — defaults to `GetSelectedProduct` when `--product` and `--all-products` are omitted; lists `id`, `title`, `status`, `status_line`, `products`, and linked `slug/T<n>` / `slug/P<n>` items.
- `boss coordinator thread show <id-or-title> [--limit <n>] [--json]` — shows thread details, linked items/subagents, and redacted message excerpts across all surviving generations in `<state_root>/coordinator-chat/` (so a freshly restarted coordinator can inspect what the previous generation discussed on an open thread).
- `boss coordinator thread tag [--thread <id> | --new "<title>"] [--product <selector>] [--turn current|<turn-id>] [--link <work-item-id>] [--json]` and `untag` — explicit turn tagging override.
- `boss coordinator thread rename <id> --title "<title>" [--status "<status-line>"] [--json]`
- `boss coordinator thread close <id> [--json]` and `reopen <id> [--json]`

Passive awareness without CLI polling:

1. **Session-start brief (`tools/boss/engine/core/src/coordinator_tmux/session_start.rs`):** Appends an engine-rendered `## Active coordinator threads` summary (open `active` and `reported` threads grouped by product with linked short IDs and status lines) so a restarted or switched (`claude` ↔ `codex`) session starts already oriented.
2. **Active UI filter context on `Send`:** When the owner sends a message while filtering the UI to thread `T`, `ChatService` stores the clean operator text on `CoordinatorChatMessageItem` (what the UI displays) while prepending a one-line `[Active UI thread filter: "<title>" (<id>, linked: ...)]` context header to the `session/prompt` wire payload so pronouns like _"Did that PR merge?"_ resolve unambiguously without extra round trips.
3. **Coordinator prompt guidance (`CoordinatorInstructions.swift`):** Instructs both Claude (`CLAUDE.md`) and Codex (`AGENTS.md`) that the engine creates and tags threads automatically — never run `boss coordinator thread tag` as routine turn ceremony; use `list`/`show` to answer questions about open threads and mutation verbs only when explicitly organizing threads at the owner's request.

### Wire contract and macOS UI interaction details

#### App wire extensions (inside existing `CoordinatorChat` and `TOPIC_COORDINATOR_CHAT`)

- `CoordinatorChatOperation` (`tools/boss/protocol/src/wire/coordinator_chat.rs`) extends `Send` with `#[serde(default)] active_thread_id: Option<String>` and adds:
  - `ListThreads { product_id: Option<String>, include_closed: bool, search: Option<String> }`
  - `CloseThread { thread_id: String }`
  - `ReopenThread { thread_id: String }`
  - `MarkThreadSeen { thread_id: Option<String>, seen_ts_ms: u64 }`
- `CoordinatorChatFetchOutcome` adds `#[serde(default)] pub threads: Vec<CoordinatorThreadSummary>` (all non-closed threads across products so product switching in the UI is instantaneous with zero round-trip flicker!) and `#[serde(default)] pub item_threads: Vec<CoordinatorChatItemThreadTags>` (`item_id` -> `Vec<String>` thread IDs for the active generation, plus cross-generation historical items when filtering a multi-generation thread).
- `CoordinatorChatTopicUpdate` adds `Threads { upserted: Vec<CoordinatorThreadSummary>, removed_ids: Vec<String>, item_threads: Vec<CoordinatorChatItemThreadTags>, threads_enabled: bool }`.

#### Presentation and interaction with existing chat features

1. **Top Threads pane (`CoordinatorThreadsPane.swift` inside `CoordinatorChatPanel`):**
   - Sits directly below `CoordinatorPaneTitlebar` and above the transcript `ScrollView` (hidden when `workBossPanel` is collapsed to 88 pt or when `coordinator_threads` flag is disabled).
   - **Zero-height empty state:** When the selected product has zero open (`active`/`reported`) threads and zero closed threads, the pane renders nothing (`EmptyView`). When zero open threads exist but closed threads exist for the product, it collapses to a quiet 24 pt bar (`"No active threads"` + `"Closed (N)"` button).
   - **Bounded vertical footprint:** Caps visible rows at 3.5 items (~132 pt max height, scrolling internally when more than 3 threads are open) so active threads never starve the chat viewport on a 14-inch MacBook display.
   - **Row anatomy:** Leading status glyph (spinning/accent when turn or subagent running; orange exclamation when a linked work item has an open human `OperatorQuestion`; green check + unread dot when `reported` and `last_seen_at < reported_at`; neutral dot otherwise), bold 1-line `title`, optional secondary product pill (`+ flunge`), 1-line secondary `status_line`, linked work-item chip (clicking calls `RevealWorkItem` on the Kanban board), and hover/trailing `×` manual close button. Clicking the row toggles `activeFilterThreadID`.
   - **Closed & Expired search popover:** Trailing `"Closed"` button in the pane header opens a popover listing `resolved`, `closed`, and `expired` threads for the selected product with instant search by title or short ID; clicking a closed thread filters the chat to inspect its messages (showing a `"Viewing closed thread · Reopen · Clear filter"` banner), and clicking `"Reopen"` restores it to `active`.
2. **Inline message badges and multi-thread (`M:N`) pills:**
   - `CoordinatorChatMessageCard` (`Operator`, `Coordinator`, `Engine`), `CoordinatorChatTurnSourceView` (background subagent reports), and `CoordinatorChatNoticeView` render compact clickable thread pills in their header strip for each thread in `itemThreadIDs[item.id]`. Clicking any pill toggles `activeFilterThreadID` to that thread; right-clicking (or clicking `"Show in full chat"` while filtered) clears the filter anchored at `item.id`.
   - If a thread spans coordinator generations (prior generation within 14-day retention + live generation), filtering to that thread fetches and prepends the prior generation's tagged items above a subtle `"Earlier coordinator session"` divider so the entire line of inquiry reads continuously across restarts.
3. **Scroll behaviour (`CoordinatorChatScrollFollowing` / `CoordinatorChatFollowState`):**
   - Entering a filter snapshots the unfiltered viewport state (`wasFollowingBottom` or anchor `item.id`), filters `transcriptItems`, and pins the filtered view to `bottomAnchorID`.
   - Clearing the filter restores `wasFollowingBottom` (pinning to latest) or scrolls directly to the requested `"Show in full chat"` `item.id`.
   - While `activeFilterThreadID != nil`, incoming `Item` or `Delta` pushes for _other_ threads update `CoordinatorChatModel.items` and `rawStreaming` silently **without** incrementing `scrollVersion` or `streamingDisplay`, preventing background chatter from jittering a filtered reading view.
4. **Background-agent cards and status row:**
   - Inline `CoordinatorChatAgentRow` cards and their nested tool calls inherit the spawning turn's thread tag and remain interactive inside the filtered view.
   - `CoordinatorChatBackgroundAgentsPopover` (`"N background agents running"` in `CoordinatorChatStatusRow`) displays each agent's linked thread badge so clicking it jumps straight to that thread's filtered view; the status bar's running-agent count and activity state remain truthful to the global session.
5. **Attention surfaces and permission safety:**
   - Open human `OperatorQuestion`s on linked work items badge the thread row orange and append one linkified `Info` notice in the thread, routing clicks via `RevealWorkItem` to the Kanban `Needs Attention` card rather than duplicating answer buttons in chat.
   - If the coordinator enters `WaitingForPermission` on a turn not matching `activeFilterThreadID`, a sticky orange banner above the composer (`"Coordinator is waiting for permission outside this thread · Show in full chat"`) ensures one click reveals the permission card.

### Kill switches

Per `BOSS_COORDINATOR.md`, two runtime flags registered in `tools/boss/engine/feature-flags/` (toggled live via `bossctl flags` with no restart or DB edit) govern the feature:

- `coordinator_threads` (`default_enabled: true`): master kill switch. Turning it off disables all thread creation, turn tagging, work-item completion notices, `thread_lifecycle_sweep`, and `boss coordinator thread` mutations, and pushes `threads_enabled: false` on `TOPIC_COORDINATOR_CHAT` so the macOS app immediately hides `CoordinatorThreadsPane`, hides message thread badges, and clears any active filter.
- `coordinator_thread_followup_classifier` (`default_enabled: true`): narrow kill switch for Tier 2 `UtilityTask::CoordinatorThread` LLM calls. Turning it off stops all utility-model HTTP calls immediately while leaving Tier 1 deterministic threads, UI filtering, lifecycle management, and CLI commands fully operational.

## Risks / open questions

- **Over-eager semantic follow-up creation on loose topic overlap.** If `UtilityTask::CoordinatorThread` links two tangentially related one-off questions into a Trigger-2 thread, the Threads pane loses signal-to-noise. Mitigation: require high classifier confidence (`>= 0.75`) with an explicit `"prefer none when uncertain"` rubric, bound candidate lookback to the last 15 unthreaded turns in the same product, never run the classifier on turns already handled by Tier 1, and isolate it behind `coordinator_thread_followup_classifier` plus one-click `×` close.
- **Root-turn vs. background-subagent CLI attribution race at turn boundaries.** If a root `Execute` tool call and a background subagent `Execute` tool call invoke `boss` on the same millisecond for different items, timestamp windowing alone would be ambiguous. Mitigation: match `PeerClass::Coordinator` RPC observations by verifying that the target work item's canonical ID or `slug/T<n>` short ID appears in the completed root `ToolCall` (`agent_session_id == None`) input or output before attributing the RPC to the root turn.
- **Cross-generation filter continuity after 14-day journal pruning.** Once `GenerationStore::prune` deletes a >14-day-old generation directory, its raw message bodies are gone even if an ancient thread is still inspected in `"Closed"`. Mitigation: `coordinator_threads` and `coordinator_thread_links` remain intact in `WorkDb` (showing title, final status line, and clickable work-item links), and the filtered chat view renders a clear `"Messages from an archived coordinator session (>14 days old) were pruned"` notice when a thread's `coordinator_thread_items` were pruned.
- **Post-report auto-resolve timing (`15m` post-view settle and `72h` inactivity default).** These defaults balance clearing finished work quickly after the owner reads it against never yanking an unseen asynchronous result out of the pane. Because every auto-resolved or expired thread remains searchable and filterable in `"Closed"` (with zero data loss) and `coordinator.thread_inactivity_hours` is runtime-configurable in Settings, tuning those windows from real daily use carries low risk.

## Proposed implementation task breakdown

Breakdown size: 7 entries (7 in-scope, 0 deferred) — Four entries deliver the first shippable deterministic slice across WorkDb/protocol storage, engine turn-and-work-item thread reconciliation, the product-scoped macOS Threads pane, and chat message badges with timeline filtering, followed by three focused entries for the coordinator CLI and session-start brief, detached UtilityModel semantic follow-up detection, and per-trigger resolution settle rules with configurable inactivity expiry. Each entry owns one cohesive capability boundary at 12-21 files (well within the 25-file planner cap and 30-file PR limit) and 800-1,250 changed lines.

### Persist coordinator thread model, protocol types, and WorkDb storage

Define the shared `boss-protocol` thread types, extend the existing app-only `CoordinatorChatOperation` / `CoordinatorChatOutcome` / `CoordinatorChatFetchOutcome` / `CoordinatorChatTopicUpdate` wire types without adding new top-level `FrontendRequest` fan-out, register the default-on `coordinator_threads` runtime kill switch, and land the independent UTC SQLite migration (`YYYYMMDD_HHMM_coordinator_threads`) in `boss-work-db`. Implement explicit `Deferred` / `Immediate` transactional storage APIs for `coordinator_threads`, `coordinator_thread_products`, `coordinator_thread_links`, `coordinator_thread_items`, and `coordinator_turn_anchors`, including task revision-chain-root normalization (`parent_task_id`), deterministic work-item and project `status_line` derivation, multi-product queries, and pruned-generation cleanup.

Task kind: project_task

Major deliverables:

1. Protocol types (`CoordinatorThreadSummary`, `CoordinatorThreadStatus`, `CoordinatorThreadCreationTrigger`, `CoordinatorThreadLink`, `CoordinatorChatItemThreadTags`), multiplexed `CoordinatorChat` wire extensions, and the default-on `coordinator_threads` feature flag.
2. Independent UTC `WorkDb` migration creating `coordinator_threads`, `coordinator_thread_products`, `coordinator_thread_links`, `coordinator_thread_items`, and `coordinator_turn_anchors` (including reserved `session_mode` and `fork_generation_id` columns).
3. `WorkDb` CRUD, lineage-root normalization, multi-product and closed-search queries, deterministic work-item `status_line` projection, and migration/upgrade unit tests.
   Likely changed files:

- `tools/boss/protocol/src/types/coordinator_threads.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/types/coordinator_chat.rs`
- `tools/boss/protocol/src/wire/coordinator_chat.rs`
- `tools/boss/protocol/src/wire/coordinator_chat_tests.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_threads.rs` (new)
- `tools/boss/engine/work-db/src/schema_coordinator_threads.rs` (new)
- `tools/boss/engine/work-db/src/coordinator_threads.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/tests/coordinator_threads_tests.rs` (new)
  Estimated size: ~14 files / ~950 changed lines

Reasoning: Separates the durable WorkDb schema migration, lineage-root query layer, and multiplexed CoordinatorChat wire types from runtime reconciliation (~14 files / ~950 lines vs ~31 files / ~2,200 lines combined, which would exceed both the 25-file and 1,500-line limits) while delivering a self-contained, migration-tested storage contract.
Scope: in-scope
Effort: medium
Dependencies: none

### Auto-create and tag threads from work items, background agents, and chat RPCs

Entry condition: `Persist coordinator thread model, protocol types, and WorkDb storage` has merged. Expose pure `TurnSpan` and subagent/root-tool attribution snapshots from `engine/coordinator-chat` (keeping `ConversationReducer` free of SQLite dependencies, while recording `active_thread_id` on `Send` in `IntentLog` and injecting the one-line active-filter prompt context header on wire dispatch). Build the deterministic Tier 1 thread reconciler in `engine/app`: auto-create and tag threads on background subagent spawns and `TaskNotification`/`Peer` completion turns, correlate root-turn `PeerClass::Coordinator` RPCs (`CreateProject`, `RequestExecution`, single started `CreateTask` vs. latent anchors for batch/queued filings) without background-subagent cross-contamination, match explicit short-id mentions and promote matched latent anchors, handle multi-product membership and `'ambient_selection'` re-homing, emit zero-token tagged `ChatService::append_notice` lines on tracked work-item completion or open human `OperatorQuestion` transitions, and serve `Fetch` hydration plus `ListThreads` / `CloseThread` / `ReopenThread` / `MarkThreadSeen` on `handle_coordinator_chat` behind `coordinator_threads`.

Task kind: project_task

Major deliverables:

1. Pure `TurnSpan` projection and `Send { active_thread_id }` wire-context plumbing in `boss-engine-coordinator-chat`, plus generation-prune callback hookup.
2. Deterministic Tier 1 thread reconciler in `engine/app` covering subagent spawns/completions, root-turn `PeerClass::Coordinator` work-item RPC correlation, latent batch/queued anchors, short-id promotion, and cross-product scoping.
3. Work-item completion and `Needs Attention` reconciliation hooks (`publish_work_invalidation` and `BrokerExecutionPublisher`) emitting tagged `ChatService::append_notice` items and `CoordinatorChatTopicUpdate::Threads` pushes, with socket-level integration tests.
   Likely changed files:

- `tools/boss/engine/coordinator-chat/src/turns.rs` (new)
- `tools/boss/engine/coordinator-chat/src/intent.rs`
- `tools/boss/engine/coordinator-chat/src/queue.rs`
- `tools/boss/engine/coordinator-chat/src/reducer.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/coordinator-chat/src/service/actor.rs`
- `tools/boss/engine/coordinator-chat/src/lib.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/coordinator_threads.rs` (new)
- `tools/boss/engine/app/src/app/handler_helpers.rs`
- `tools/boss/engine/app/src/app/broker_publisher.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/app/src/app/projects.rs`
- `tools/boss/engine/app/src/app/executions.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_threads.rs` (new)
  Estimated size: ~17 files / ~1250 changed lines

Reasoning: Delivers the complete deterministic Tier 1 engine thread pipeline — pure TurnSpan projection, subagent and root-turn Coordinator RPC attribution, latent batch-chore anchors, zero-token work-item completion notices, and live CoordinatorChat topic updates — as one end-to-end engine capability that unblocks the macOS UI, CLI, and classifier tracks in parallel.
Scope: in-scope
Effort: large
Dependencies: Persist coordinator thread model, protocol types, and WorkDb storage

### Build the product-scoped Threads pane in the macOS coordinator panel

Entry condition: `Auto-create and tag threads from work items, background agents, and chat RPCs` has merged (may run in parallel with `Expose coordinator thread CLI verbs and session-start thread brief` and `Detect semantic follow-up turns and refine thread titles via UtilityModel`). Decode `CoordinatorThreadSummary`, `CoordinatorChatItemThreadTags`, and `CoordinatorChatTopicUpdate.threads` in `app-macos`, bind `ChatViewModel.selectedProduct?.id` into `CoordinatorChatModel` so switching products scopes the visible threads list with zero RPC round-trip delay (including multi-product threads with `+ <slug>` badges), and mount `CoordinatorThreadsPane` at the top of `CoordinatorChatPanel`. Support zero-height collapse when empty, 3.5-row bounded scrolling, live status indicators (running, orange `Needs attention`, green `reported` with unread dot), linked work-item reveal clicks, manual `×` close, and the `"Closed"` popover with instant title/short-id search and reopen. Verify every visual state with quiet `--capture-to` screenshots registered via `boss attach --caption`.

Task kind: project_task

Major deliverables:

1. Wire parsers, request senders (`ListThreads`, `CloseThread`, `ReopenThread`, `MarkThreadSeen`), and product-scoped thread state in `CoordinatorChatModel` respecting the live `threads_enabled` kill-switch state.
2. `CoordinatorThreadsPane` and `"Closed"` search/reopen popover mounted at the top of `CoordinatorChatPanel`, with empty collapse, 3.5-row height cap, multi-product pills, work-item reveal chips, and manual close.
3. Unit tests and quiet `--capture-to` screenshot fixtures (`boss attach --caption`) covering empty/collapsed, single active thread, >3 scrollable threads, multi-product badge, `Needs attention`, `reported` unread dot, and the `"Closed"` search popover.
   Likely changed files:

- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorThreadsModels.swift` (new)
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorThreadsPane.swift` (new)
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatPanel.swift`
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+CoordinatorChat.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/BossCoordinatorChatCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorThreadsPaneTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`
  Estimated size: ~13 files / ~950 changed lines

Reasoning: Ships a standalone, screenshot-verifiable macOS capability — decoding live thread summaries, scoping the top Threads pane to the active product, revealing linked work items, closing/reopening threads, and searching closed threads — while keeping combined app-macos UI changes (~1,850 lines across pane and timeline filtering) split below the 1,500-line per-PR cap.
Scope: in-scope
Effort: medium
Dependencies: Auto-create and tag threads from work items, background agents, and chat RPCs

### Add chat message thread badges, timeline filtering, and scroll preservation

Entry condition: `Build the product-scoped Threads pane in the macOS coordinator panel` has merged (serialized after the Threads pane task rather than parallel because both substantially co-edit `CoordinatorChatModel.swift`, `CoordinatorChatPanel.swift`, and `BossCoordinatorChatCapture.swift`; forward-port and build directly on the pane state). Complete the first shippable end-to-end slice: render clickable multi-thread pill badges on `Operator`, `Coordinator`, `Peer`/`TurnSource`, and `Notice` cards plus linked-thread badges inside `CoordinatorChatBackgroundAgentsPopover`; wire `activeFilterThreadID` selection from pane rows and message pills (auto-clearing when switching to a product that does not own the filtered thread); filter `transcriptItems` (including cross-generation tagged items), `streamingDisplay`, and `outgoing` to the active thread while passing `active_thread_id` on `Send`; preserve unfiltered scroll position and suppress off-filter `scrollVersion` jumps; render the off-filter `WaitingForPermission` safety banner and `"Show in full chat"` context jump; and report `MarkThreadSeen` when viewing a thread's latest items.

Task kind: project_task

Major deliverables:

1. Clickable multi-thread (`M:N`) badges on message, subagent-report, notice, and background-agents-popover rows, plus `"Show in full chat"` anchored jump.
2. Timeline filtering (`transcriptItems`, `streamingDisplay`, `outgoing`, cross-generation history divider, sticky filter/closed-thread banner, off-filter pending-permission banner, and `Send` `active_thread_id` tagging) with `MarkThreadSeen` reporting.
3. Unfiltered scroll-anchor preservation, off-filter `scrollVersion` isolation in `CoordinatorChatModel` / `CoordinatorChatScrollFollowing`, unit tests, and `--capture-to` before/after screenshots (`boss attach --caption`) across unfiltered badged chat, single-thread and multi-thread filtered views, and off-filter permission warning states.
   Likely changed files:

- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatPanel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatMessageViews.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatTurnSource.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatBackgroundAgents.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorThreadsPane.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatScrollFollowing.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/BossCoordinatorChatCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatThreadFilterTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`
  Estimated size: ~12 files / ~900 changed lines

Reasoning: Completes the interactive chat filtering experience — inline M:N message pills, cross-generation filtered transcript projection, unfiltered scroll-anchor restoration, off-filter permission safety banner, and MarkThreadSeen reporting — serialized after the Threads pane entry because both substantially co-edit CoordinatorChatModel.swift, CoordinatorChatPanel.swift, and BossCoordinatorChatCapture.swift.
Scope: in-scope
Effort: medium
Dependencies: Build the product-scoped Threads pane in the macOS coordinator panel

### Expose coordinator thread CLI verbs and session-start thread brief

Entry condition: `Auto-create and tag threads from work items, background agents, and chat RPCs` has merged (touches files disjoint from `CoordinatorChat/*.swift` and the classifier crate, so it may run in parallel with the two macOS UI tasks and the follow-up classifier task). Add one consolidated `FrontendRequest::CoordinatorThreads { operation }` / `FrontendEvent::CoordinatorThreadsResult` RPC gated to interactive `PeerClass::Coordinator` and human terminal callers (refused to `Worker`, `Progression`, and `BackgroundCoordinator`). Implement `boss coordinator thread` (`list`, `show` with redacted cross-generation message excerpts, `tag`, `untag`, `rename`, `close`, `reopen`) in `tools/boss/cli/src/coordinator.rs`, inject an engine-rendered `## Active coordinator threads` section into the session-start brief (`coordinator_tmux/session_start.rs`), and add concise non-bookkeeping thread guidance to `CoordinatorInstructions.swift` for both Claude and Codex.

Task kind: project_task

Major deliverables:

1. Multiplexed `CoordinatorThreads` wire request/event, tier-policy confinement (denying `Worker`, `Progression`, and `BackgroundCoordinator`), and `engine/app` handler including redacted cross-generation `show` excerpts.
2. `boss coordinator thread` CLI subcommands (`list`, `show`, `tag`, `untag`, `rename`, `close`, `reopen`) defaulting `list` to `GetSelectedProduct`.
3. `## Active coordinator threads` injection in `coordinator_tmux/session_start.rs` and Claude/Codex guidance in `CoordinatorInstructions.swift`, with CLI, tier-matrix, and prompt tests.
   Likely changed files:

- `tools/boss/protocol/src/types/coordinator_threads.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/client/src/replay.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/frontend_event_kind.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/coordinator_threads_cli.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/cli/src/coordinator.rs`
- `tools/boss/app-macos/Sources/Ghostty/CoordinatorInstructions.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorInstructionsTests.swift`
  Estimated size: ~21 files / ~950 changed lines

Reasoning: Bundles the single multiplexed CoordinatorThreads RPC, its worker-tier confinement, the boss coordinator thread CLI verbs, session-start brief injection, and Claude/Codex instructions into one cohesive coordinator-awareness slice (~21 files / ~950 lines, within the 25-file planner budget) that runs in parallel with the SwiftUI chat views and UtilityModel classifier.
Scope: in-scope
Effort: medium
Dependencies: Auto-create and tag threads from work items, background agents, and chat RPCs

### Detect semantic follow-up turns and refine thread titles via UtilityModel

Entry condition: `Auto-create and tag threads from work items, background agents, and chat RPCs` has merged (may run in parallel with the two macOS UI tasks and `Expose coordinator thread CLI verbs and session-start thread brief`). Create the focused `tools/boss/engine/coordinator-thread-classifier` crate (mirroring `tools/boss/engine/comment-classifier` with minimal Bazel visibility), add `UtilityTask::CoordinatorThread` (defaulting to Haiku 4.5, override `BOSS_UTILITY_MODEL_COORDINATOR_THREAD`), and register the default-on `coordinator_thread_followup_classifier` kill switch. Run detached post-turn classification only on unlinked human root turns against open/recent threads and the last 15 `coordinator_turn_anchors` (all prompt inputs nonce-fenced as data) to attach conversational continuations, promote earlier one-shot Q&A or batch-filed chores into a new Trigger-2 thread with retroactive tagging of prior turns, and perform one-time title refinement on generic `'seed'` subagent titles without renaming settled titles.

Task kind: project_task

Major deliverables:

1. `boss-engine-coordinator-thread-classifier` crate, `UtilityTask::CoordinatorThread` in `boss-engine-utility-model`, and the default-on `coordinator_thread_followup_classifier` feature flag.
2. Detached post-turn follow-up classification (`none` / `attach_existing` / `promote_prior_turns` at `confidence >= 0.75`) with retroactive `coordinator_thread_items` tagging and live `CoordinatorChatTopicUpdate::Threads` pushes.
3. One-time title polish for `'seed'` subagent threads (preserving settled `'work_item'`, `'utility_refined'`, and `'manual'` titles) plus loopback/mock `UtilityModel` tests covering batch-chore follow-up promotion, one-off Q&A non-creation, and keyless graceful degradation.
   Likely changed files:

- `tools/boss/engine/coordinator-thread-classifier/BUILD.bazel` (new)
- `tools/boss/engine/coordinator-thread-classifier/Cargo.toml` (new)
- `tools/boss/engine/coordinator-thread-classifier/src/lib.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/utility-model/src/task.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_thread_followup_classifier.rs` (new)
- `tools/boss/engine/work-db/src/coordinator_threads.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app/coordinator_threads.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_thread_followup.rs` (new)
  Estimated size: ~13 files / ~900 changed lines

Reasoning: Isolates the Tier 2 LLM inference surface in its own minimal-visibility boss-engine-coordinator-thread-classifier crate with its own runtime kill switch (coordinator_thread_followup_classifier), keeping keyless deterministic Tier 1 threads independent and testable without external model calls.
Scope: in-scope
Effort: medium
Dependencies: Auto-create and tag threads from work items, background agents, and chat RPCs

### Manage automatic thread resolution, configurable inactivity expiry, and settings

Entry condition: `Add chat message thread badges, timeline filtering, and scroll preservation` and `Detect semantic follow-up turns and refine thread titles via UtilityModel` have merged (ordered after the follow-up classifier task because both co-edit `work-db/src/coordinator_threads.rs` and `engine/app/src/app/coordinator_threads.rs`; forward-port the classifier's `followup` trigger logic preservingly). Register `coordinator.thread_inactivity_hours` (`IntSettingSpec`, default `72`, min `1`, max `720`) in `boss-engine-settings` and expose it in the macOS Coordinator settings tab (`SettingsView.swift`). Implement the per-trigger automatic resolution transitions (`reported` -> `resolved` once `last_seen_at >= reported_at` and the owner sends an unrelated turn or 15 minutes of post-view quiet time pass; conversational `followup` Q&A resolving after 2 unrelated owner turns or 2 hours of quiet time) and wire `thread_lifecycle_sweep` onto `spawn_sweep_loop` every 60 seconds to expire threads with no chat or linked-work-item activity past `coordinator.thread_inactivity_hours`.

Task kind: project_task

Major deliverables:

1. Registered `coordinator.thread_inactivity_hours` integer setting (`default: 72`, `min: 1`, `max: 720`) in `boss-engine-settings` and Coordinator settings control in `SettingsView.swift` (with `--capture-to` screenshot verification via `boss attach --caption`).
2. Per-trigger `reported` -> `resolved` settle state machine driven by `last_seen_at`, subsequent unrelated turn counts, and reply reactivation across `subagent`, `work_item`, and `followup` triggers.
3. Periodic `thread_lifecycle_sweep` on `spawn_sweep_loop` expiring inactive threads while honoring linked work-item execution progress in `last_activity_at`, with deterministic clock tests covering every resolution and expiry transition.
   Likely changed files:

- `tools/boss/engine/settings/src/lib.rs`
- `tools/boss/engine/work-db/src/coordinator_threads.rs`
- `tools/boss/engine/core/src/thread_lifecycle_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/coordinator_threads.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_thread_lifecycle.rs` (new)
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorThreadSettingsTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`
  Estimated size: ~12 files / ~800 changed lines

Reasoning: Groups the per-trigger post-report resolution state machine, the 60-second inactivity expiry sweep, and the runtime-configurable coordinator.thread_inactivity_hours setting after timeline MarkThreadSeen reporting and Trigger-2 follow-up creation have landed, avoiding three-way merge conflicts in coordinator_threads.rs.
Scope: in-scope
Effort: medium
Dependencies: Add chat message thread badges, timeline filtering, and scroll preservation, Detect semantic follow-up turns and refine thread titles via UtilityModel

Non-blocking merge-order hints:

- Expose coordinator thread CLI verbs and session-start thread brief / Detect semantic follow-up turns and refine thread titles via UtilityModel: Parallel tracks after `Auto-create and tag threads from work items, background agents, and chat RPCs`; if the CLI entry adds query or mutation helpers to `tools/boss/engine/work-db/src/coordinator_threads.rs` or `tools/boss/engine/app/src/app/coordinator_threads.rs`, rebase whichever branch merges second to retain both sets of helpers.
- Expose coordinator thread CLI verbs and session-start thread brief / Manage automatic thread resolution, configurable inactivity expiry, and settings: Parallel tracks; if both are in flight simultaneously and the CLI entry touches `tools/boss/engine/work-db/src/coordinator_threads.rs`, rebase the later branch cleanly without dropping lifecycle or CLI helpers.
