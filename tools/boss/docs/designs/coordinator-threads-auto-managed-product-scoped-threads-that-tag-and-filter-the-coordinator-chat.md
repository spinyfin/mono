# Coordinator Threads: engine-inferred, product-scoped thread tags and perpetual history over a single coordinator chat

- Date: 2026-12-14
- Status: proposed — design for review
- Scope: `tools/boss/protocol`, `tools/boss/engine`, `tools/boss/cli`, `tools/boss/app-macos`
- Related designs: [Native SwiftUI coordinator chat panel](native-swiftui-coordinator-chat-panel.md), [Optional Codex coordinator](codex-as-an-optional-coordinator-driver.md), [Background coordinator gatekeeper](background-coordinator-gatekeeper-for-worker-questions.md), [Cut per-change file fan-out](cut-per-change-file-fan-out-in-the-boss-codebase.md), [Worker screenshot evidence attachments](worker-screenshot-evidence-attachments.md)
- Related operational contracts: [Coordinator session handoff](../coordinator-session-handoff.md), [Attention lifecycle](../attention-lifecycle.md), [BOSS_COORDINATOR.md](../../../../BOSS_COORDINATOR.md)

The central bet is that non-linear lines of inquiry in the coordinator chat are best managed as an **engine-inferred relational tagging overlay on one perpetual, engine-owned coordinator conversation history** — never as separate forked conversations by default, never tied to a single ephemeral ACP session transcript, and never dependent on manual or model-authored thread bookkeeping. The engine archives conversation turns durably across coordinator restarts, resets, rotations, driver switches, and compactions; imports existing session transcripts; and creates, backfills, updates, and resolves threads automatically from deterministic runtime signals first, using a narrow asynchronous utility-model pass only for unlinked semantic follow-ups, pre-project ongoing efforts, and seed title polish.

## Verdict

Keep one interactive coordinator session (`boss-coordinator`), persist a **perpetual per-product conversation history** in `WorkDb` (`state.db`), and layer an engine-owned **Threads** overlay projected to the thin SwiftUI chat client over the existing `CoordinatorChat` RPC and `coordinator.chat` topic:

1. **Perpetual cross-session coordinator history (prerequisite foundation).** Today `CoordinatorChatOperation::Fetch` serves only the single live `ChatService` generation (wiping the GUI chat on every reset, crash, 150k-token rotation, or Claude/Codex switch), while `GenerationStore` prunes non-live `wire.jsonl` directories at 14 days or 256 MiB. Keep `GenerationStore` as the 14-day raw ACP wire flight recorder, and archive reduced, fail-closed credential-redacted turns and items into `WorkDb` (`coordinator_history_sessions`, `coordinator_history_turns`, `coordinator_history_turn_products`, `coordinator_history_items`, `coordinator_history_fts`) with **perpetual retention by default** (`coordinator.history_retention_days = 0`). An idempotent startup importer backfills surviving `coordinator-chat/<generation_id>/` directories plus existing Claude (`~/.claude/projects/<encoded-cwd>/*.jsonl`) and Codex (`rollout-*.jsonl`) transcripts. `coordinator.handoff` stays strictly the 16 KiB single-writer proactive brief for incoming model sessions, while `CoordinatorChatOperation::FetchHistory` lets the GUI scroll back continuously across earlier sessions with compact session/compaction dividers.
2. **Tagging and filtering, with an explicit future fork seam.** Every durable chat item and engine notice can belong to zero, one, or multiple threads (`M:N`). A product-scoped **Threads pane** sits at the top of `CoordinatorChatPanel`; message cards render clickable thread badges; clicking a thread row or badge filters the chat timeline (across all sessions) to that thread while preserving unfiltered scroll position. `coordinator_threads` reserves `session_mode = 'tagged' | 'forked'` and `fork_generation_id` so optional fork-backed threads can be added later without schema or UI churn.
3. **One thread per request, resolved when its work is filed (zero routine model bookkeeping).** A request from the owner gets a thread named after its topic. Filing a task, chore, project, batch or started run from that conversation attaches the item and resolves an ordinary request thread (ongoing efforts follow their work instead); the board card tracks the work from there. A back-and-forth that has filed nothing, a running background agent, or an unanswered coordinator question keeps a thread listed. See [One thread per request](#one-thread-per-request).
4. **Zero-token work-item completion notices.** When a tracked work item finishes (`done` / `cancelled`) or opens a human `OperatorQuestion`, the engine appends a concise, linkified `ChatService::append_notice` item recorded in perpetual history and tagged to the thread — burning zero interactive coordinator tokens.
5. **Resolution follows the conversation, not the board.** A thread that filed its work is `resolved` and stays resolved while that work runs, is reviewed, merges and completes. Its status notices are still recorded in its history, and discussing the item later reopens the same thread. Closed and resolved threads remain searchable and filterable via `"Closed"`.
6. **Runtime kill switches and staged rollout.** Ships live behind default-on `coordinator_persistent_history`, `coordinator_threads`, `coordinator_thread_followup_classifier`, and `coordinator_thread_per_request`. Twelve PR-sized entries (10–24 files each) land perpetual history and GUI scroll-back first (entries 1–2), deliver the first shippable deterministic threads slice (entries 3–7: `WorkDb` thread storage, `CoordinatorChat` wire contract with thread and thread-filtered history RPC serving, Tier 1 auto-attribution reconciler, product-scoped macOS Threads pane, and inline badges/filtering), and follow with the CLI/brief surface, Trigger-2 follow-up classifier, Trigger-3 ongoing-effort promotion/backfill, per-trigger lifecycle/effort-following sweep, and runtime integer-setting transport/controls (entries 8–12).

## Codebase baseline and findings

Inspecting the repository at HEAD surfaced six structural facts — including how every coordinator history surface reads and stores data today — that directly constrain the design:

1. **Current coordinator history surfaces are split across an ephemeral 1-generation GUI RPC, 14-day pruned raw ACP wire journals, unindexed driver transcripts, and a 16 KiB rolling handoff:**
   - **GUI chat (`tools/boss/engine/app/src/app/coordinator_chat.rs` and `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`):** `CoordinatorChatOperation::Fetch { after_seq }` queries only `server_state.coordinator_chat()` (the single live `ChatService`). Whenever the coordinator restarts, resets, rotates at 150k context tokens (`coordinator_size_rotation`), crashes, or switches driver (`claude` ↔ `codex`), `CoordinatorChatFetchOutcome.generation` changes and `CoordinatorChatModel` replaces `items`, wiping all prior sessions from the chat UI. Within a single generation, ACP context compaction shrinks the agent's prompt window while `wire.jsonl` retains pre-compaction items.
   - **Per-generation ACP journals (`tools/boss/engine/coordinator-chat/src/retention.rs`):** `GenerationStore` writes `<state_root>/coordinator-chat/<generation_id>/{wire.jsonl, intent.jsonl, snapshot.json, images/}` and `create_and_prune` deletes non-live directories older than `DEFAULT_MAX_AGE = 14 days` or exceeding `DEFAULT_MAX_TOTAL_BYTES = 256 MiB`. In `retention_tests::measure_generation_disk_cost`, 250 turns of raw `wire.jsonl` consume 2.60 MB (~10.4 KB/turn) largely from ~15-char streaming deltas and repeated 27.6 KB `available_commands_update` frames; once reduced into completed `CoordinatorChatItem`s with bounded tool excerpts (`DEFAULT_TOOL_TEXT_LIMIT`), the same turn costs ~1.2 KB (~10× smaller).
   - **Background coordinator conversation reader (`tools/boss/engine/app/src/app/coordinator_conversation.rs` and `coordinator-chat/src/conversation.rs`):** `GetCoordinatorConversation` calls `load_archived_generations_since` + `fetch_live_generation` and scrubs text fail-closed through `DefaultConversationRedactor` and `CredentialRedactor`, but only sees non-pruned `<14d` ACP generations.
   - **Legacy / driver-native session transcripts (`tools/boss/engine/core/src/coordinator_handoff.rs` and `driver/src/transcript_store.rs`):** Claude Code writes raw session JSONL files under `~/.claude/projects/<encoded-session-cwd>/*.jsonl` (read for token-usage accounting and cited only as a last-resort grep fallback in `session_start.rs`), and Codex writes rollout JSONL files under `sessions/**/rollout-*.jsonl`. Neither is imported into an engine record today.
   - **Session handoff (`tools/boss/docs/coordinator-session-handoff.md`):** `metadata["coordinator.handoff"]` in `WorkDb` is a single-writer, 16 KiB model-authored summary of active world facts and prohibitions verified by `writer_spawn_token` and per-session write credentials — designed for proactive first-turn prompt injection, not historical conversation storage.
2. **Work items and multi-week projects outlive many coordinator sessions in SQLite `WorkDb`.** Tasks, chores, and projects live in `WorkDb` (`state.db`) and routinely span weeks of coordinator resets, context rotations, auto-upgrades, and Claude/Codex switches. Tagging thread membership onto 14-day pruned `GenerationStore` files would orphan ongoing-effort threads mid-project; threads require a durable `WorkDb` history substrate.
3. **`PeerClass::Coordinator` RPCs have no turn correlation today, and OS PID ancestry alone cannot separate root turns from background subagents.** `ServerState::classify_peer` (`tools/boss/engine/app/src/app/trust.rs`) classifies calls descending from `current_boss_pid()` as `PeerClass::Coordinator`. Because both `claude-agent-acp` and `codex-acp` host background subagents inside the same runtime process tree, subagent `Bash` calls share OS ancestry with `current_boss_pid()`. However, in `ConversationReducer` (`tools/boss/engine/coordinator-chat/src/reducer/agents.rs`), subagent tool calls carry `tool.agent_session_id == Some(subagent_session_id)` whereas root-turn tool calls have `tool.agent_session_id == None && tool.parent_tool_call_id == None`. Correlating `PeerClass::Coordinator` RPCs against root `Execute` tool calls cleanly separates foreground filings from background-subagent reads.
4. **Work-item completions do not currently emit anything into coordinator chat.** Background subagent completions open an autonomous turn (`CoordinatorChatTurnOrigin::TaskNotification` or `Peer`), whereas `WorkDb` task/chore/project completions (`handler_helpers.rs:publish_work_invalidation`, `broker_publisher.rs:publish_classified_work_item_changed`) emit nothing to chat. `ChatService::append_notice` (`tools/boss/engine/coordinator-chat/src/service.rs`) already appends durable `Notice` items and pushes them on `TOPIC_COORDINATOR_CHAT` at zero model-token cost.
5. **The engine already tracks the app's active product chooser and single-file feature flags.** `ServerState::selected_product_state` (`tools/boss/engine/app/src/app/selected_product.rs`) tracks `ReportSelectedProduct` per live app `session_id`, and `tools/boss/engine/feature-flags/src/flags/<name>.rs` registers new runtime flags with zero shared-file edits.
6. **Top-level RPC fan-out is expensive, whereas `CoordinatorChatOperation` and `CoordinatorChatTopicUpdate` are multiplexed.** Extending app-only `FrontendRequest::CoordinatorChat` (`tools/boss/protocol/src/wire/coordinator_chat.rs`) and `TOPIC_COORDINATOR_CHAT` adds zero top-level RPC fan-out for history pagination and UI thread actions; only the CLI needs one multiplexed `FrontendRequest::CoordinatorThreads` verb (`tools/boss/cli/src/coordinator.rs`).

## Goals

- Persist a durable, engine-owned, per-product record of coordinator conversations in `WorkDb` across restarts, resets, 150k-token size rotations, driver switches, and compactions — importing existing ACP generations and Claude/Codex transcripts and allowing smooth scroll-back through earlier sessions in `CoordinatorChatPanel`.
- Render an active-product-scoped **Threads pane** at the top of `CoordinatorChatPanel`, switching instantaneously when `ChatViewModel.selectedProduct` changes and collapsing to zero height when empty.
- Tag owner messages, coordinator replies, background-agent activity/reports, and engine completion notices with zero, one, or multiple threads (`M:N`), supporting one-click filtering of the cross-session chat timeline to a single thread and back.
- Create threads automatically and conservatively across three triggers — (1) background subagent spawns and active work-item kickoffs, (2) follow-ups on earlier one-shot Q&A or batch/queued filings, and (3) sustained multi-turn coordination on an ongoing effort or project (backfilling earlier correspondence across sessions) — while leaving standalone one-off Q&A untagged.
- Link threads durably (`M:N`) to projects, tasks/chores (normalized to revision-chain roots), and background subagents so asynchronous completions and `Needs Attention` transitions land tagged in their thread and update its live status line.
- Manage thread lifecycle per trigger: transition finished single-deliverable threads out of the active pane once viewed and moved on from, keep ongoing-effort threads open while their underlying project/effort remains open, support one-click manual close, expire inactive threads after configurable timeouts, and keep closed/expired threads searchable and filterable.
- Keep all history storage, thread inference, backfill, and reconciliation in the engine (`WorkDb` + `engine/app`), leaving `app-macos` a thin presentation client and giving the coordinator session read/override visibility via `boss coordinator thread` and its session-start brief.
- Keep the data model and wire contract open to an optional per-thread forked conversation mode in the future without implementing session forking now.

## Non-goals

- **Forked per-thread coordinator sessions in v1.** Clicking a thread filters the perpetual single-coordinator conversation; it does not switch ACP sessions or fork model context.
- **Replacing `coordinator.handoff` with raw transcript replay in the LLM prompt.** Incoming coordinator sessions continue to receive the concise 16 KiB `coordinator.handoff` brief (plus an active-threads summary), never megabytes of raw historical turns injected into context.
- **Terminal-backend (`Ghostty`) scroll-back or threads UI.** Cross-session GUI scroll-back, the Threads pane, and inline message pills belong to `CoordinatorChatPanel`; engine-side history/thread archival and `boss coordinator thread` CLI remain active regardless of UI attachment.
- **Manual thread-management ceremony.** No "New Thread" dialog is required; common paths work with zero human or model upkeep.
- **Routing `boss-bg-coordinator` (gatekeeper) traffic into interactive chat or threads.** Unattended gatekeeper triage remains isolated; threads reflect only human-facing `Needs Attention` cards (`operator_questions.status = 'open'`) on tracked work items.
- **Waking the interactive coordinator LLM on every worker PR merge.** Work-item completion notices use `ChatService::append_notice` (zero model tokens); the model takes a turn only when the owner replies.

## Alternatives considered

### 1. Conversation topology: separate forked ACP sessions per thread vs. single-session relational tagging

- **Alternative 1A — Fork a separate ACP coordinator session per thread.**
  - **Why not chosen:** Explicitly rejected as the default by the repo owner; fractures cross-thread world-state awareness (an operational constraint stated in one thread would be invisible in sibling sessions without multi-writer handoff races); multiplies live adapter subprocesses and prompt-cache costs; and cannot express `M:N` messages bridging two efforts.
  - _Preserving future fork optionality:_ `coordinator_threads` includes `session_mode TEXT NOT NULL DEFAULT 'tagged'` and nullable `fork_generation_id TEXT`, while `coordinator_history_sessions` keys items by `session_id` so a future opt-in forked thread can bind its own `ChatService` generation cleanly.

### 2. Attribution authority: coordinator-model CLI bookkeeping vs. LLM-only classifier vs. deterministic engine signals + narrow `UtilityModel` pass + CLI escape hatch

- **Alternative 2A — Model-only CLI bookkeeping (`boss coordinator thread tag` on every turn).**
  - **Why not chosen:** Drifts under context pressure and compaction, adds ~1–3 s tool-call latency to routine turns, and cannot tag asynchronous work-item completions or backfill imported transcripts while idle.
- **Alternative 2B — Pure `UtilityModel` LLM classification on every turn.**
  - **Why not chosen:** Fails whenever `ANTHROPIC_API_KEY` is unconfigured (interactive Claude runs on subscription login) and pays external API latency to rediscover IDs (`subagentSessionId`, `task_...`, `proj_...`) the engine already holds.
- **Chosen — Three-tier engine-owned attribution.** Deterministic signals handle subagent spawns/reports, work-item kickoffs, project-lineage sustained-coordination thresholds, explicit short-id mentions, and active UI filters synchronously at zero token cost; detached `UtilityTask::CoordinatorThread` runs only on unlinked human turns for Trigger-2 semantic follow-ups, pre-project Trigger-3 topic clusters, and one-time seed title polish; `boss coordinator thread` provides coordinator read visibility and explicit user-requested overrides.

### 3. History and thread storage: 14-day `GenerationStore` JSONL vs. Swift client storage vs. perpetual `WorkDb` history + 14-day raw wire flight recorder

- **Alternative 3A — Keep history only in `<generation_id>/wire.jsonl` (`GenerationStore`) and prune thread tags after 14 days / 256 MiB.**
  - **Why not chosen:** Fails Addendum 2 and breaks ongoing-effort threads: multi-week projects (such as a multi-PR CAS migration) routinely outlive 14 days and dozens of coordinator resets/rotations, and raw `wire.jsonl` files neither index per-product history nor include pre-chat-backend Claude/Codex transcripts. Conversely, keeping raw uncompacted `wire.jsonl` forever would store 10× redundant streaming deltas on disk.
- **Alternative 3B — Store perpetual history and threads in `app-macos` local storage.**
  - **Why not chosen:** Violates the thin-client boundary, misses turns/notices while the app window is closed, and blinds `boss coordinator thread` CLI and server-side backfill.
- **Chosen — Store reduced, fail-closed-redacted conversation sessions, turns, per-product memberships, items, FTS5 index, and thread tables in `WorkDb` (`state.db`) with perpetual default retention, while keeping `GenerationStore` (`wire.jsonl`) at 14 days / 256 MiB as the raw ACP wire flight recorder.** Collapsing streaming deltas and bounding raw tool stdout shrinks storage ~10× (~1.2 KB/turn, ~440 MB/year at 1,000 turns/day) while making cross-session scroll-back, FTS backfill, and `WorkDb` joins instantaneous.

### 4. Work-item completion delivery: waking the coordinator via `session/prompt` vs. tagged `ChatService::append_notice`

- **Alternative 4A — Enqueue an engine `session/prompt` on every tracked work-item completion.**
  - **Why not chosen:** Burns ~30k–200k cached tokens per merged chore/task and blocks the single-flight `TurnQueue` ahead of live owner input just to restate structured `WorkDb` facts.
- **Chosen — Emit a concise, linkified `ChatService::append_notice` item archived in `WorkDb` history and tagged to the thread.** Zero model tokens and zero `TurnQueue` blocking.

### 5. Ongoing-effort thread model: pure view onto a `Project` row vs. separate `coordinator_threads` object with `M:N` links and primary-project coalescing

- **Alternative 5A — Model an ongoing-effort thread strictly as a view/projection onto `projects` (`thread == project`).**
  - **Why not chosen:** Ongoing coordination frequently begins _before_ a project is filed (3–5 architectural turns debating options), often spans a primary project _plus_ side diagnostic chores or a follow-up project in another product, and sometimes tracks an operational/infrastructure effort with chores only and no `Project` row. A `projects`-only view cannot represent zero-project or multi-project/chore correspondence.
- **Alternative 5B — Separate `coordinator_threads` objects with unconstrained duplicate creation per child task.**
  - **Why not chosen:** Would fragment one project's correspondence across half a dozen child-task threads instead of showing the whole effort in one place.
- **Chosen — Separate `coordinator_threads` object linked `M:N` via `coordinator_thread_links` (`0`, `1`, or multiple projects/tasks/chores), paired with canonical primary-project coalescing.** At most one auto-managed open thread owns a given primary `project_id`: turns referencing that project, its design doc, any of its child tasks, or their PRs resolve through `WorkDb` lineage onto that single thread (upgrading an initial `CreateProject` thread to `ongoing_effort` once sustained coordination occurs), while still allowing a thread to start with zero projects (linking the project later when filed) or link companion chores and sibling projects across products.

## Chosen approach

### Architecture and invariants

```mermaid
flowchart TD
    UI["SwiftUI CoordinatorChatPanel (app-macos thin client)<br/>CoordinatorThreadsPane + perpetual scroll-back + thread filter"]
    RPC["FrontendRequest::CoordinatorChat & TOPIC_COORDINATOR_CHAT"]
    Hist["Engine History Archiver & Importer<br/>(live ChatService turns + Claude/Codex/generation import + DefaultConversationRedactor)"]
    Rec["Engine Thread Reconciler<br/>(Tier 1 deterministic + Tier 2 UtilityTask::CoordinatorThread + Tier 3 CLI)"]
    DB[("WorkDb (state.db)<br/>coordinator_history_* (perpetual) + coordinator_threads_*")]
    Wire[("GenerationStore (14d / 256 MiB)<br/>raw ACP wire.jsonl flight recorder")]

    UI <--> RPC
    RPC <--> Hist
    RPC <--> Rec
    Hist --> DB
    Rec <--> DB
    Hist <--> Wire
```

Load-bearing invariants:

1. **Perpetual single-conversation continuity with zero hidden or pruned messages.** Every conversational turn across coordinator restarts, resets, size rotations, driver switches, and compactions is archived in `WorkDb` (redacted of session secrets and internal handoff control prompts) and remains reachable by scrolling back in the unfiltered chat timeline; thread tags attach metadata badges and enable cross-session subset filtering without mutating the timeline.
2. **A message sent while viewing a thread filter never disappears from that filter.** Submitting a prompt while `active_thread_id` is selected synchronously tags the outgoing prompt, tool/agent rows, and coordinator reply with `active_thread_id`.
3. **Subagent background CLI reads never cross-contaminate foreground turns.** Only `PeerClass::Coordinator` RPCs matched to a root-turn `Execute` tool call (`agent_session_id == None && parent_tool_call_id == None`) can attribute work items to the active foreground turn.
4. **Work-item tracking normalizes through lineage roots and coalesces onto open project efforts.** Linking a task or chore normalizes through `parent_task_id` to its revision-chain root; turns touching a child task or PR of a `Project` that owns an open thread coalesce onto that project's thread unless the owner explicitly creates a separate thread.
5. **Asynchronous results never auto-close before the owner reorients, and ongoing-effort threads never auto-close while their effort is active.** Single-deliverable async threads transition `active -> reported -> resolved` only after the owner views the report and moves on; `ongoing_effort` threads remain `active` while any linked `Project` or child task is non-terminal.
6. **Hidden permission stalls are impossible under an active filter.** If a turn outside `activeFilterThreadID` enters `WaitingForPermission`, `CoordinatorChatPanel` renders a sticky jump-to-permission banner above the composer.

### Prerequisite capability: perpetual coordinator history across sessions

#### Storage in `WorkDb` and separation from raw `GenerationStore`

An early independent UTC migration (`YYYYMMDD_HHMM_coordinator_history` in `tools/boss/engine/work-db/src/schema_migration_registry.rs`, `legacy_version: None`) adds the durable conversation archive:

```sql
CREATE TABLE coordinator_history_sessions (
    session_id          TEXT PRIMARY KEY,              -- 'chs_<hex>' (or deterministic 'gen:<generation_id>')
    source_kind         TEXT NOT NULL,                 -- 'chat_generation' | 'claude_transcript' | 'codex_transcript'
    generation_id       TEXT UNIQUE,                   -- set for native chat generations
    driver              TEXT NOT NULL,                 -- 'claude' | 'codex'
    spawn_token         TEXT,                          -- matches CoordinatorTmuxRecord.spawn_token when known
    start_reason        TEXT,                          -- CoordinatorStartReason slug ('operator_reset', 'context_size_rotation', ...)
    handoff_write_id    TEXT,                          -- handoff write_id active at session start, if any
    source_key          TEXT NOT NULL UNIQUE,          -- idempotent import key ('gen:<id>' or canonical transcript path + first-record uuid)
    started_at          INTEGER NOT NULL,              -- Unix epoch ms
    ended_at            INTEGER
);

CREATE TABLE coordinator_history_turns (
    turn_uid                TEXT PRIMARY KEY,          -- '<session_id>:turn:<turn_seq>'
    session_id              TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
    turn_seq                INTEGER NOT NULL,
    primary_product_id      TEXT REFERENCES products(id),
    product_source          TEXT NOT NULL,             -- 'explicit' | 'selected_product' | 'work_item' | 'unscoped'
    compaction_before       INTEGER NOT NULL DEFAULT 0,-- 1 if context compaction occurred immediately before this turn
    latent_work_items_json  TEXT NOT NULL DEFAULT '[]',-- unpromoted batch/queued root work_item_ids from this turn
    referenced_entities_json TEXT NOT NULL DEFAULT '[]',-- normalized project_ids, root task_ids, PR numbers, design_doc_paths
    owner_excerpt           TEXT NOT NULL DEFAULT '',  -- fail-closed redacted (<= 400 chars)
    reply_excerpt           TEXT NOT NULL DEFAULT '',  -- fail-closed redacted (<= 400 chars)
    started_at              INTEGER NOT NULL,          -- Unix epoch ms
    ended_at                INTEGER NOT NULL
);
CREATE INDEX idx_coord_hist_turns_time ON coordinator_history_turns(started_at DESC, turn_uid DESC);
CREATE INDEX idx_coord_hist_turns_session ON coordinator_history_turns(session_id, turn_seq);

CREATE TABLE coordinator_history_turn_products (
    turn_uid    TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
    product_id  TEXT NOT NULL REFERENCES products(id),
    PRIMARY KEY (turn_uid, product_id)
);
CREATE INDEX idx_coord_hist_turn_products_by_product
    ON coordinator_history_turn_products(product_id, turn_uid);

CREATE TABLE coordinator_history_items (
    item_uid        TEXT PRIMARY KEY,                  -- '<session_id>:<item_id>'
    session_id      TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
    turn_uid        TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
    item_id         TEXT NOT NULL,                     -- generation-local CoordinatorChatItem.id ('user-1', 'msg-4', ...)
    item_seq        INTEGER NOT NULL,
    created_at      INTEGER NOT NULL,                  -- Unix epoch ms
    item_kind       TEXT NOT NULL,                     -- 'message' | 'thought' | 'tool_call' | 'agent' | 'notice' | 'turn_boundary'
    item_json       TEXT NOT NULL                      -- redacted CoordinatorChatItem JSON (deltas collapsed, tool text bounded)
);
CREATE INDEX idx_coord_hist_items_session_seq ON coordinator_history_items(session_id, item_seq);
CREATE INDEX idx_coord_hist_items_turn_seq ON coordinator_history_items(turn_uid, item_seq);
CREATE INDEX idx_coord_hist_items_created ON coordinator_history_items(created_at DESC, item_seq DESC);

CREATE VIRTUAL TABLE coordinator_history_fts USING fts5(
    item_uid UNINDEXED,
    turn_uid UNINDEXED,
    searchable_text
);
```

- **Fail-closed redaction and media durability:** Before any turn or item is written to `WorkDb` (whether live from `ChatService` or imported from disk), engine control prompts (`[Boss handoff authorization id=...]`, `[Boss reset request id=...]`) are excluded, and message/tool text passes through `CredentialRedactor` and `DefaultConversationRedactor` (`tools/boss/engine/coordinator-chat/src/conversation.rs`) so handoff credentials and secret-shaped tokens never enter perpetual SQLite or FTS5 storage. Prompt attachment images are content-addressed under `<state_root>/coordinator-chat-media/<sha256>.<ext>` (`0700` dir) so images in historical turns survive `GenerationStore` pruning.
- **Per-product attribution:** At turn creation, `primary_product_id` and `coordinator_history_turn_products` record the active product from `ServerState::selected_product_state()` (`product_source = 'selected_product'`) and add any explicit product(s) resolved from short-id selectors (`slug/T<n>`, `slug/P<n>`), product slugs, or root-turn `PeerClass::Coordinator` RPCs (`'explicit'` / `'work_item'`).
- **Retention policy:** Default is **perpetual** (`coordinator.history_retention_days = 0`, `0 = Keep forever`). Because streaming deltas and `available_commands_update` wire frames are already collapsed, perpetual SQLite storage costs ~1.2 KB/turn (~440 MB/year at 1,000 turns/day), while `GenerationStore` continues pruning raw `wire.jsonl` directories at 14 days / 256 MiB with zero effect on `WorkDb` chat history or thread tags. A non-zero value makes the [lifecycle sweep](#managed-lifecycle-concrete-resolution-rules-and-inactivity-expiry) permanently delete older turns from `WorkDb`.

#### Importing existing session transcripts

On engine startup (once behind `coordinator_persistent_history`, idempotent via `coordinator_history_sessions.source_key`), a background importer splits parsing from persistence so `boss-engine-coordinator-chat` keeps zero `boss-work-db` dependency: `tools/boss/engine/coordinator-chat/src/history_import.rs` parses and fail-closed redacts pre-existing conversations into plain session/turn/item records, and `tools/boss/engine/app/src/app/coordinator_history.rs` resolves product memberships against `WorkDb` and inserts them in chronological order:

1. **Surviving ACP chat generations (`<state_root>/coordinator-chat/<generation_id>/`):** Recovers each non-live generation via `recover_from_files`, scrubs items through `DefaultConversationRedactor`, extracts turn spans and work-item/product references, and inserts `source_kind = 'chat_generation'`.
2. **Existing Claude Code coordinator transcripts (`~/.claude/projects/<encoded-coordinator-cwd>/*.jsonl`):** Resolves the coordinator's working directory encoding (the same path helper used by `coordinator_handoff.rs`), parses `user`, `assistant`, `tool_use`/`tool_result`, and `compact_boundary` JSONL entries into `CoordinatorChatItem`s (`compaction_before = 1` on post-compaction turns), infers product memberships from `slug/T<n>`, `slug/P<n>`, `task_...`, `proj_...`, and repo-path references against `WorkDb`, scrubs fail-closed via `DefaultConversationRedactor`, and inserts `source_kind = 'claude_transcript'`.
3. **Existing Codex coordinator rollout transcripts (`rollout-*.jsonl` under the coordinator's Codex sessions root):** Parses user/assistant/tool items with the same redaction and product-inference pass as `source_kind = 'codex_transcript'`.

#### Interaction with `coordinator.handoff` and GUI cross-session scroll-back

- **Complementary separation from `coordinator.handoff`:** `coordinator.handoff` (`metadata["coordinator.handoff"]`) remains unchanged as the **proactive, model-authored 16 KiB operational brief** delivered on a fresh session's first turn (holding active world facts, timestamps, and prohibitions). Perpetual history never dumps old transcripts into the model's context window (which would defeat context-size rotations and resets); instead, it powers **human GUI scroll-back, thread filtering, retroactive thread backfill, and on-demand CLI search (`boss coordinator thread show`)**, replacing slow last-resort grepping of `~/.claude/projects/*.jsonl`. At each session start, `coordinator_history_sessions` stamps `spawn_token`, `start_reason`, and `handoff_write_id` so every session transition in chat is linked to the exact handoff boundary that bridged it.
- **GUI scroll-back across sessions (`CoordinatorChatOperation::FetchHistory`):** Entry 1 introduces `CoordinatorChatOperation::FetchHistory { before_cursor: Option<String>, product_id: Option<String>, limit: u32 }` returning `CoordinatorChatHistoryPage { items: Vec<CoordinatorChatHistoricalItem>, session_dividers: Vec<CoordinatorChatSessionDivider>, next_cursor: Option<String> }` (without `thread_id` or `item_threads`, since thread tables and domain types do not exist yet). Once thread storage lands, Entry 4 (`Extend CoordinatorChat wire contract and serve thread and thread-filtered history RPCs`) extends `FetchHistory` with `#[serde(default)] thread_id: Option<String>` and `CoordinatorChatHistoryPage` with `#[serde(default, skip_serializing_if = "Vec::is_empty")] item_threads: Vec<CoordinatorChatItemThreadTags>`, wired through `work-db/src/coordinator_history.rs` and `app/coordinator_history.rs`. When `CoordinatorChatFetchOutcome.generation` advances across a reset or rotation, `CoordinatorChatModel` keeps the prior generation's items in the timeline above a compact `"New coordinator session · <driver> · <reason> · handoff saved"` divider (and renders `"Context compacted"` on `compaction_before` boundaries), fetching older pages transparently as the owner scrolls near the top while `CoordinatorChatScrollFollowing` preserves viewport anchor height.

### Thread data model in `WorkDb`

A second independent UTC migration (`YYYYMMDD_HHMM_coordinator_threads`, `legacy_version: None`) adds the four thread tables referencing durable `coordinator_history_items(item_uid)` and `coordinator_history_turns(turn_uid)`:

```sql
CREATE TABLE coordinator_threads (
    id                  TEXT PRIMARY KEY,              -- 'thr_<hex>'
    primary_product_id  TEXT NOT NULL REFERENCES products(id),
    product_source      TEXT NOT NULL,                 -- 'explicit' | 'ambient_selection'
    title               TEXT NOT NULL,
    title_source        TEXT NOT NULL,                 -- 'seed' (pending) | 'work_item' | 'utility_refined' | 'manual'
    status_line         TEXT NOT NULL DEFAULT '',
    status              TEXT NOT NULL,                 -- 'active' | 'reported' | 'resolved' | 'closed' | 'expired'
    creation_trigger    TEXT NOT NULL,                 -- 'subagent' | 'work_item' | 'followup' | 'ongoing_effort' | 'manual'
    primary_project_id  TEXT REFERENCES projects(id),  -- canonical primary project for ongoing-effort coalescing, if project-backed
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
CREATE INDEX idx_coord_threads_primary_project
    ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL;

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
    target_kind  TEXT NOT NULL,                        -- 'project' | 'work_item' | 'subagent'
    target_id    TEXT NOT NULL,                        -- canonical proj_ / task_ id, or '<gen_id>:<subagent_session_id>'
    product_id   TEXT,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (thread_id, target_kind, target_id)
);
CREATE INDEX idx_coord_thread_links_by_target
    ON coordinator_thread_links(target_kind, target_id);

CREATE TABLE coordinator_thread_items (
    thread_id      TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
    item_uid       TEXT NOT NULL REFERENCES coordinator_history_items(item_uid) ON DELETE CASCADE,
    turn_uid       TEXT REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
    tag_source     TEXT NOT NULL,                      -- 'engine_subagent' | 'engine_work_item' | 'engine_selector' | 'engine_backfill' | 'active_filter' | 'utility_followup' | 'utility_ongoing_effort' | 'cli_manual'
    created_at     INTEGER NOT NULL,
    PRIMARY KEY (thread_id, item_uid)
);
CREATE INDEX idx_coord_thread_items_by_item
    ON coordinator_thread_items(item_uid);
CREATE INDEX idx_coord_thread_items_by_thread
    ON coordinator_thread_items(thread_id, turn_uid, item_uid);
```

### Thread creation and membership rules

#### One thread per request

Decided by the owner on 2026-12-23. The first design opened a thread for each started work item and kept it active until the item finished, so the Threads pane repeated several Kanban columns: every request became both a thread and a card. A thread is for conversation. When a request turns straight into a work item there is nothing left to converse about, and the card is enough. When it does not, the back-and-forth is exactly what a thread is for.

The engine decides all of this; the app hides nothing.

1. A request gets a thread named after its topic. A message on a topic that already has a thread joins it.
2. When a task, chore, project, batch or started run is filed from the conversation, in the same turn or after a long discussion, the item is attached and the thread resolved.
3. A thread is not resolved while something in it is unfinished: a background agent whose result has not been reported in a coordinator reporting turn, or a question the coordinator asked in chat that the owner has not answered. A question is recognised deterministically from any coordinator message in the turn, scanning the whole reply other than fenced code, quotes, and a courtesy sign-off. Native agent completion in the transcript is not that report.
4. A linked work item never keeps a thread active, and its progress, review, merge or completion never brings one back. Its notices are still recorded in the thread's history.
5. Asking about or discussing the item later reopens the same thread. A turn that merely mentions several items reopens nothing.
6. The list does not flicker. Filings are processed once the whole turn has completed and the thread is resolved in the same pass, so a request filed in one turn is never published as active. A new thread is listed only if it is still open when the turn ends, or as soon as it starts a background agent.
7. A question answered straight away opens nothing. A follow-up creates the thread with the earlier exchange included. A bare acknowledgement, a passing mention or a status roundup does nothing. Reopening a resolved thread takes a positive signal in the owner's turn, recognised from its wording: a question, a request or a correction.

Each filing is settled once, so a reopened thread stays open until something newer is filed from it. On its first pass the engine resolves open threads that only a work item was holding; their history and links are kept and they remain under `"Closed"`. Hand-made threads are never resolved this way.

There are no new latent anchors or later promotions: every filing has a thread. `latent_work_items_json` now records which turns filed something, and rows written earlier are still read, so discussing an item filed under the old rules promotes its filing turn into a thread that stays open.

#### Turn spans in `engine/coordinator-chat`

`ConversationReducer` stays free of SQLite dependencies and exposes a pure `TurnSpan` projection over its items (`Operator` turns carrying any `active_thread_id` from `Send`, autonomous `TaskNotification` / `Peer` subagent turns carrying `subagent_session_id`, and standalone `append_notice` items). Tagging a `TurnSpan` inserts `coordinator_thread_items` rows for every durable `item_uid` in that span so filtering to `thread_id` displays the complete exchange (`M:N` across threads when one turn bridges multiple efforts).

#### Tier 1: Deterministic engine signals (synchronous, zero LLM cost)

1. **Active UI filter (`tag_source = 'active_filter'`):** If `CoordinatorChatOperation::Send` carried `active_thread_id: Some(tid)`, the turn attaches immediately to `tid` (reopening `tid` to `active` if `reported`, `resolved`, or `expired`).
2. **Subagent spawn & completion (`tag_source = 'engine_subagent'`):** Root turns spawning one or more background subagents (`launch_mode != Foreground`) attach `<gen>:<subagent_session_id>` to the turn's existing thread(s), or create one `active` thread (`creation_trigger = 'subagent'`) shared across parallel research agents spawned in that turn. Autonomous reporting turns for `<gen>:<subagent_session_id>` attach deterministically via `coordinator_thread_links`.
3. **Explicit work-item and project selector mentions (`tag_source = 'engine_selector'`):** Resolves unambiguous selectors (`slug/T<n>`, `slug/P<n>`, bare `T<n>`/`P<n>`, `task_...`, `proj_...`, PR `#<n>`, and `design_doc_path`) against `WorkDb` (normalizing task revisions to chain roots and mapping project child tasks to any open project thread). An open thread about the item takes the turn. A finished one is reopened only when the completed turn names that one item and files nothing further. An item with no thread but an earlier `latent_work_items_json` anchor promotes that anchor into a `followup` thread with the filing turn retroactively tagged.
4. **Root-turn `PeerClass::Coordinator` RPC correlation (`tag_source = 'engine_work_item'`):** Joins `PeerClass::Coordinator` work-item RPCs against completed root `Execute` tool calls (`agent_session_id == None`) containing the target canonical or short ID. Everything the turn filed, one item or a batch, started or queued, attaches to the turn's conversation thread. With none, an item that already has a thread returns to it and the rest share one new thread (`creation_trigger = 'work_item'`), which is resolved in the same pass.

#### Tier 2: Detached `UtilityModel` follow-up and topic classifier (`UtilityTask::CoordinatorThread`)

When a human-initiated root turn completes with no thread attached by Tier 1 (and `coordinator_thread_followup_classifier` is enabled), a detached task calls `UtilityTask::CoordinatorThread` (default `claude-haiku-4-5-20251001`, override `BOSS_UTILITY_MODEL_COORDINATOR_THREAD`, dedicated `tools/boss/engine/coordinator-thread-classifier` crate) with nonce-fenced redacted excerpts from open/recent threads and recent unthreaded `coordinator_history_turns` in the active product:

- `none` — standalone one-off Q&A; remains unthreaded in `coordinator_history_turns`.
- `open_request { title, status_line }` (`confidence >= 0.75`) — a request that this turn neither completed nor filed, such as a proposal awaiting a decision. Offered only when the turn has no thread of its own.
- `attach_existing { thread_ids }` (`confidence >= 0.75`) — attaches natural-language continuations without explicit IDs (for instance, _"Yes, go with option B"_).
- `promote_followup { prior_turn_uids, linked_work_item_ids, product_id, title, status_line }` (`confidence >= 0.75`, **Trigger 2**) — promotes a follow-up on an earlier one-shot question or batch-filed chore (`creation_trigger = 'followup'`), retroactively tagging `prior_turn_uids` + the current turn. A promoted thread with no filing of its own stays open even if the item it discusses was filed earlier.
- `promote_ongoing_effort { prior_turn_uids, product_id, title, status_line }` (`confidence >= 0.80`, **Trigger 3b**, sequenced in the ongoing-effort slice) — promotes a sustained pre-project or unlinked technical effort when the current turn + $\ge 2$ prior substantive turns ($\ge 3$ turns total spanning $\ge 30$ minutes or $\ge 2$ sessions) coordinate on the same specific topic.
- **One-time title refinement:** Resolves a pending `'seed'` name before the new thread is first shown, writing a short noun phrase from the owner's words (`title_source = 'utility_refined'`). When there is no credential, no usable exchange, or no noun phrase, it settles the full work-item/agent fallback (`title_source = 'work_item'`). It never renames settled `'work_item'`, `'utility_refined'`, or `'manual'` titles. New threads are named from the owner's words (or the full work-item/agent fallback) when they are first shown.

#### One topic, one thread

A conversation, the background agents it launches and the work items it files are one topic. They are recorded by different paths (the reconciler and the detached classifier) in either order, so membership is settled on structural evidence and never by comparing titles:

- **Joining.** An agent or a filing joins the thread its launching turn is already on. When the classifier then places a filing turn in an earlier discussion, the filing's own new thread is combined into that discussion, which is resolved. A report turn (task notification or peer message) is on its sender's open thread before anything it launches or files is placed, so those join it too.
- **Late classification.** A turn whose only thread was opened by its own agent or work item is still offered to the classifier, because that thread was opened without looking at the earlier conversation. After the model answers, membership is read again: if the chosen earlier turns have since joined one thread, the current turn joins it too; if they joined several, nothing changes.
- **Combining.** Two open threads in one product are combined when one was opened by a turn that the other holds as conversation, when both have the same main work item, or when the same agent opened both. A turn that holds several conversation threads or opened several threads is ambiguous and combines nothing. A hand-made thread is never absorbed, and threads with different primary projects are never combined. This runs in the reconciliation pass, after a classifier decision, and once at startup for duplicates that are already open.
- **What survives.** The hand-made thread, else the conversation, else the older one. It takes over the other's messages, links, products, agent activity and notices, and is unread if either was. The retired id is kept in `coordinator_thread_aliases` and resolves to the survivor, so a deterministic id such as `thr_agent_<gen>_<turn>` cannot reopen the duplicate and a client holding the old id keeps working. Clients receive the retired ids in `removed_ids`, and each merged one's survivor in `merged_ids`; the app moves an active filter and unsent messages to the survivor, and clears a filter whose thread was removed without one.

### Ongoing-effort threads (Trigger 3): project relationship, promotion threshold, and cross-session backfill

Implemented in [PR #5585](https://github.com/spinyfin/mono/pull/5585). Ongoing efforts are the explicit exception to [One thread per request](#one-thread-per-request): sustained coordination follows linked work, while ordinary request threads still resolve on filing. This preserves project correspondence across sessions without converting a narrow child-task request into the project's effort thread. An open project thread can be upgraded in place; a derived parent-project link alone cannot trigger that upgrade.

1. **Relationship between threads and projects:**
   - Every thread is a first-class `coordinator_threads` row linked `M:N` through `coordinator_thread_links` (`target_kind IN ('project', 'work_item', 'subagent')`). A thread can therefore link **zero projects** (an architectural or operational effort before any project exists, or a chore-only effort), **one primary project** (`primary_project_id = proj_...`, plus any companion diagnostic chores), or **multiple projects/chores** across products (e.g., an engine project paired with a rollout project in a sibling repo).
   - **Canonical primary-project coalescing:** Overlap with projects is handled by enforcing at most one auto-managed open thread per `primary_project_id`. Whenever a turn references `proj_X`, its `design_doc_path`, any child task (`task.project_id == proj_X`), or a PR bound to those tasks, entity resolution maps the turn to `proj_X`'s existing thread rather than opening per-task threads — giving the owner one unified correspondence view for the entire project while preserving the flexibility to link side chores or start before `proj_X` existed.
2. **Concrete promotion signal and threshold ("we keep coming back to this" without promoting passing mentions):**
   - **Substantive-mention filter (anti-noise rule):** Every root turn records `referenced_entities_json` normalized to effort clusters (`project:<proj_id>` via `task -> chain_root -> project_id`, or standalone `task:<root_id>`). To prevent morning board roundups or passing comparisons from spawning threads, a turn counts as a **substantive coordination hit** for cluster `C` only if: (a) `C` is referenced in the operator's prompt and the turn mentions $\le 2$ distinct project clusters total, OR (b) a recorded root-turn coordinator create/start operation targeted `C` or one of its child tasks. Turns mentioning $\ge 3$ unrelated project clusters with no targeted mutation are treated as digest/passing mentions and do **not** increment promotion counts.
   - **Deterministic promotion threshold (Trigger 3a):** When cluster `C` accumulates **$\ge 3$ substantive coordination turns** in perpetual `coordinator_history_turns` whose earliest and latest turns span **$\ge 30$ minutes OR $\ge 2$ coordinator sessions** (`session_id`s), the engine promotes `C` into an `ongoing_effort` thread (`creation_trigger = 'ongoing_effort'`, `primary_project_id = proj_id`). If an open `work_item` thread already exists for `proj_id` (from `CreateProject`), it upgrades `creation_trigger` in place to `'ongoing_effort'` so its lifecycle tracks the whole project.
   - **Semantic topic-cluster threshold (Trigger 3b):** For sustained discussions with no `WorkDb` project/task IDs yet, `UtilityTask::CoordinatorThread` promotes `creation_trigger = 'ongoing_effort'` only when **$\ge 3$ substantive unlinked turns** in the same product (current turn + $\ge 2$ prior turns within a 30-day lookback, spanning **$\ge 30$ minutes or $\ge 2$ sessions**) address the same concrete engineering effort at `confidence >= 0.80` under an explicit `"reject passing mentions, status summaries, and loose theme similarity"` rubric. If a `CreateProject` RPC later runs in a turn on that thread, `primary_project_id` and `coordinator_thread_links` attach to the existing thread automatically.
3. **Cross-session backfill (`tag_source = 'engine_backfill'`):**
   - Whenever an `ongoing_effort` thread forms late (or links a `project_id` / `work_item_id`), the engine backfills prior correspondence across **all perpetual `coordinator_history_sessions`** (including imported Claude/Codex transcripts and earlier ACP generations):
     1. Queries `coordinator_history_turns` for every earlier turn whose `referenced_entities_json` contains the linked `project_id`, any child `task_id` of that project, any PR number `#<n>` bound to those tasks, or the project's `design_doc_path`.
     2. Queries `coordinator_history_fts` for product-qualified project slugs, qualified project short ids, or exact design-document paths. Bare project words never qualify. PR numbers and document paths resolve only within the turn's product; ambiguous references are ignored. Semantic backfill includes classifier-selected topic anchors and searches perpetual history for their exact owner phrases (at least 16 characters), including turns outside the 30-day classifier window. All candidates must already belong to a linked product; backfill never assigns products to historical turns.
     3. Inserts `coordinator_thread_items` (`tag_source = 'engine_backfill'`) for every item in those earlier turns. Backfill runs on initial promotion or a newly linked project/work item, including CLI links. Later archive passes tag only new substantive turns. Durable removal records preserve manual untag/unlink decisions.
   - Closed, resolved and expired effort threads are decisions, not fresh promotion opportunities: replaying or extending old project evidence does not recreate or mutate them. Explicit reopen or owner reply reactivation can resume the existing conversation.

### Thread naming, live status line, and product scoping

- **Title (`title`, stored in full):** A thread is named after the topic of the conversation, as a short noun phrase using the owner's own words where possible, written by the detached naming pass (`title_source = 'utility_refined'`). It does not take the title of a work item filed from it. If no topic name can be generated, fall back to the full work-item or agent name (`title_source = 'work_item'`). CLI renames (`'manual'`) are the other settled source. Once a name has been shown, automatic turns never rename the thread; only an explicit rename does. Do not cut the stored title at a fixed character count — the pane row truncates with an ellipsis.
- **Pane order:** Open threads are listed in three groups, applied on first load and on every update, newest activity first (id descending on ties) within each group: (1) the coordinator asked the owner something in chat and is waiting for the reply (`awaiting_owner_reply`; not work-item question cards, which the board shows), (2) running threads, (3) finished threads with an unread result. Remaining reported threads follow. This extends the rule that active threads come before completed ones.
- **Live status line (`status_line`, <= 80 chars):**
  1. Open human blocker: `"Needs attention · <short-id> question open"`.
  2. Running subagents: `"Agent running · <agent.name>"` (or `"N agents running"`).
  3. Live linked projects / work items: Project `"Design running"`, `"Design in review · PR #<n>"`, `"Active · <done>/<total> tasks done (<active> running)"`, `"Done · <total>/<total> tasks complete"`; Task/chore `"Queued"`, `"Running · <driver>"`, `"In review · PR #<n>"`, `"Merging · PR #<n>"`, `"Done · PR #<n> merged"`. Several unfinished items are counted by state, running first (`"1 running · 1 queued"`), and a running item is never hidden behind a queued one or an idle project. A reported thread returns to `active` when an agent or item on it starts running.
  4. Conversational / subagent report: concise 1-line outcome summary (`"Result reported in chat"`, `"Answered"`).
- **Product scoping and cross-product threads:** Every linked project or work item inserts its `product_id` into `coordinator_thread_products`. Cross-product efforts appear in the Threads pane under either product with a `+ <other-slug>` pill. Switching `ChatViewModel.selectedProduct` swaps the Threads pane instantaneously and clears `activeFilterThreadID` only if the filtered thread does not belong to the newly selected product.

### Managed lifecycle, concrete resolution rules, and inactivity expiry

Thread `status` follows `active`, `reported`, `resolved`, `closed`, `expired`. Only `active` and `reported` threads appear in the primary Threads pane; `resolved`, `closed`, and `expired` threads remain searchable and filterable in `"Closed"` with their full history.

| Thread                        | Stays `active` while…                                                                   | Then                                                                        |
| ----------------------------- | --------------------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| Has filed work                | A linked agent has not reported, or a coordinator question in the thread is unanswered. | `resolved`, immediately once neither applies.                               |
| Discussion with nothing filed | The owner is still talking about it.                                                    | `resolved` by the follow-up rule below.                                     |
| Background agent              | Any linked agent is running or its result is not yet reported.                          | `reported` when it reports; `resolved` if the conversation also filed work. |
| Hand-made                     | Until closed by hand.                                                                   | Never resolved by filings or timers.                                        |

The table describes request threads. With one thread per request on, filing resolves an ordinary request once its agent and chat questions are settled. Ongoing efforts instead stay active while any linked project, child task, or chore is unfinished; their work state is shared by agent reporting and the sweep.

#### Automatic clearing

`thread_lifecycle_sweep` runs every 60 seconds on `spawn_sweep_loop`. The rules live in `tools/boss/engine/coordinator-thread-lifecycle` and read an explicit clock. The research and follow-up rules apply to `active` and `reported` threads other than hand-made and ongoing-effort ones. A thread with a running agent is left alone. An unanswered coordinator question holds the thread against both resolution rules; inactivity expiry still applies.

- **Research result** (an agent reported and the owner has not written in the thread since): once the owner has viewed it, `resolved` after 1 unrelated owner message or 15 minutes of quiet. An unread result waits, until it expires.
- **Follow-up conversation** (anything else with nothing running, including a filed thread the owner reopened with a question): `resolved` after 2 unrelated owner messages or 2 hours of quiet.
- **Inactivity** (`coordinator.thread_inactivity_hours`, default `72`, `1`–`720`): `expired` after that long without activity, read or not.

Activity is conversation in the thread, a background agent starting or reporting, and reopening it by hand. Engine notices and work-item progress are not activity. Viewing a thread restarts its quiet period but does not postpone expiry. An unrelated message is a completed owner turn (including image-only messages), sent after the last activity or view, that is not tagged to the thread; the count is derived from history, so the `unrelated_turns_since_report` column is unused.

**Ongoing-effort lifecycle decision:** any unfinished linked project, child task or chore keeps the effort active, including queued work. Once all linked work finishes it becomes reported, and resolves only after its result is viewed. A finished linked result never expires unread, regardless of dormancy. Only unlinked efforts expire using `coordinator.ongoing_effort_inactivity_days` (default 14, range 1–90). This interprets “dormant” as unlinked rather than silently discarding an unread work result. Runtime disabling `coordinator_ongoing_effort_threads` leaves existing effort lifecycle state unchanged.

#### Returning, closing and reopening

- **Manual close and reopen:** Clicking `×` (or `boss coordinator thread close <id>`) sets `status = 'closed'`, `close_reason = 'manual'`. Manually closed threads are never reopened by background status churn — only by explicit `"Reopen"` or a new owner turn sent while filtering/referencing the thread.
- **Queued items (`coordinator_thread_per_request` off, topic grouping on):** A linked `todo` item with `autostart = 0` is filed but not set to start, so it does not count as non-terminal work in the table above: the thread can report and resolve while it is queued. A `reported` thread returns to `active` when an agent or item on it starts running; an already `resolved` thread does not. With `coordinator_thread_topic_grouping` off, every non-terminal item keeps the thread `active` and running work does not reactivate it.
- **Reply reactivation:** A new owner turn about a `resolved` or `expired` thread's topic or items returns it to `active`. The follow-up classifier offers expired threads for 72 hours after expiry with one thread per request on, or 24 hours otherwise; this window starts at expiry rather than at the old conversation. Item questions, review fixes, CI fixes, merging and completion do not; the board and its question cards cover those.

#### Settings and history retention

The sweep reads its settings through `SettingsStore::get_int` on every pass. `boss-engine-settings` loads integer settings from `settings.toml` at engine start, so an edit takes effect on restart until integers gain a runtime transport and Coordinator settings controls.

`coordinator.history_retention_days` (default `0` = keep forever, `0`–`3650`), when non-zero, permanently deletes turns that ended before the cutoff, with their items, search rows and thread tags, and the images no remaining item refers to. Sessions and threads are kept. The engine remembers the cutoff so a replayed transcript cannot restore a deleted turn. Retention still runs when `coordinator_threads` is off, because history is kept either way.

### Coordinator CLI surface and session awareness

One multiplexed RPC `FrontendRequest::CoordinatorThreads { operation }` / `FrontendEvent::CoordinatorThreadsResult` (admitted to `PeerClass::Coordinator` and human terminal `PeerClass::Other`; denied to `Worker`, `Progression`, and `BackgroundCoordinator`) backs `boss coordinator thread` in `tools/boss/cli/src/coordinator.rs`:

- `boss coordinator thread list [--product <selector>] [--all-products] [--include-closed] [--search <text>] [--json]` — defaults to `GetSelectedProduct`.
- `boss coordinator thread show <id-or-title> [--limit <n>] [--json]` — displays thread metadata, linked projects/tasks/subagents, and redacted message excerpts across **all perpetual `WorkDb` history sessions**. The excerpt text is returned only inside an engine-rendered data-not-instructions fence (`fenced_text`).
- `boss coordinator thread tag [--thread <id> | --new "<title>"] [--product <selector>] [--turn current|<turn-uid>] [--link <work-item-or-project-id>] [--json]` and `untag`. `--turn current` needs a live coordinator chat snapshot and is refused without one; a manual turn tag also covers items appended to that turn later. Untagging a link also removes the parent project and product memberships that only it justified.
- `boss coordinator thread rename <id> --title "<title>" [--status "<status-line>"] [--json]` — a status set here overrides the derived one (an open operator question still shows first) until cleared with `--status ""`.
- `boss coordinator thread close <id> [--json]` and `reopen <id> [--json]`

Passive session awareness:

1. **Session-start brief (`tools/boss/engine/core/src/coordinator_tmux/session_start.rs`):** Appends an engine-rendered `## Active coordinator threads` summary alongside `coordinator.handoff` so a restarted or switched (`claude` ↔ `codex`) session starts oriented on open lines of inquiry without bloating `coordinator.handoff`.
2. **Active UI filter header on `Send`:** Prepends `[Active UI thread filter: "<title>" (<id>, linked: ...)]` on the wire prompt when the owner sends a message inside an active UI filter while storing clean operator text on `CoordinatorChatMessageItem`.
3. **Coordinator prompt guidance (`CoordinatorInstructions.swift`):** Instructs Claude and Codex that thread creation, backfill, and tagging are automatic — never run `boss coordinator thread tag` as routine turn ceremony.

### Wire contract and macOS UI interaction details

- **Multiplexed `CoordinatorChat` operations (`tools/boss/protocol/src/wire/coordinator_chat.rs`):**
  - `FetchHistory { before_cursor: Option<String>, product_id: Option<String>, thread_id: Option<String>, limit: u32 }` (Entry 1 introduces `before_cursor`, `product_id`, and `limit` without `thread_id` or `item_threads`; Entry 4 adds `#[serde(default)] thread_id` and populates `CoordinatorChatHistoryPage.item_threads` via `work-db/src/coordinator_history.rs` and `app/coordinator_history.rs`)
  - `Send` extended with `#[serde(default)] active_thread_id: Option<String>`
  - `ListThreads { product_id: Option<String>, include_closed: bool, search: Option<String> }`
  - `CloseThread { thread_id: String }`, `ReopenThread { thread_id: String }`, `MarkThreadSeen { thread_id: Option<String>, seen_ts_ms: u64 }`
  - `CoordinatorChatFetchOutcome` adds `threads: Vec<CoordinatorThreadSummary>` and `item_threads: Vec<CoordinatorChatItemThreadTags>`; `CoordinatorChatTopicUpdate` adds `Threads { upserted, removed_ids, item_threads, threads_enabled }`.
- **Top Threads pane (`CoordinatorThreadsPane.swift`):** Zero-height `EmptyView` when empty (24 pt `"No active threads · Closed (N)"` bar when only closed threads exist); capped at 3.5 visible rows (~132 pt) with internal scroll; order is awaiting a chat reply, then running, then unread results; status glyph (question mark while waiting for a chat reply, running spinner, orange board `Needs attention`, green `reported` unread check, ongoing-effort project glyph), full `title` truncated with an ellipsis in the row, optional `+ <other-slug>` pill, `status_line`, clickable Kanban `RevealWorkItem` chip, `×` close button, and `"Closed"` search/reopen popover.
- **Cross-session scroll-back, inline `M:N` pills, and scroll/permission safety:** Clicking a thread row or message pill filters `transcriptItems` across perpetual cross-session history (`FetchHistory { thread_id }`) and live items with session-boundary dividers; `"Show in full chat"` clears the filter anchored at `item_uid`; off-filter incoming items/deltas do not bump `scrollVersion`; and off-filter `WaitingForPermission` renders a sticky orange jump banner above the composer.

### Kill switches

Seven runtime flags in `tools/boss/engine/feature-flags/src/flags/` (all `default_enabled: true`, toggled live via `bossctl flags` with no restart or DB edit):

- `coordinator_persistent_history`: gates live `WorkDb` turn archival, startup transcript import, and `FetchHistory` cross-session scroll-back (falling back cleanly to single-generation `Fetch`).
- `coordinator_threads`: master threads kill switch; turning it off disables thread creation, tagging, backfill, completion notices, thread clearing by `thread_lifecycle_sweep` (history retention still runs), and `boss coordinator thread` mutations, and pushes `threads_enabled: false` so `app-macos` hides `CoordinatorThreadsPane`, hides badges, and clears any active filter.
- `coordinator_thread_followup_classifier`: isolates Tier 2 `UtilityTask::CoordinatorThread` LLM calls while keeping deterministic Tier 1 threads, project-cluster ongoing-effort promotion, cross-session history, UI filtering, and CLI commands operational.
- `coordinator_thread_topic_grouping`: gates joining filings to the turn's thread, re-placing turns whose own agent or item opened their thread, joining report turns to their sender's thread, combining duplicates, and the queued-item lifecycle rules. Turning it off stops further grouping; threads already combined stay combined, and their retired ids keep resolving.
- `coordinator_ongoing_effort_threads` (default on): gates deterministic and semantic effort promotion, project adoption/coalescing, backfill (including CLI links), and effort-specific lifecycle transitions. Disabling it preserves existing tags and merges and leaves existing effort lifecycle state unchanged.
- `coordinator_thread_per_request`: gates [One thread per request](#one-thread-per-request). Turning it off restores threads that stay open until their work finishes, along with latent anchors and their promotion; threads already resolved stay resolved.
- `coordinator_thread_lifecycle_sweep`: gates the periodic [lifecycle sweep](#managed-lifecycle-concrete-resolution-rules-and-inactivity-expiry), both thread clearing and history retention. Turning it off leaves threads and history as they are; threads already cleared stay under Closed, and deleted turns stay deleted.
- `coordinator_thread_hide_until_named`: hides unsettled `seed` threads from clients until naming settles them as `utility_refined` or `work_item`. Turning it off immediately republishes and lists hidden `seed` threads with their fallback name.

## Risks / open questions

- **Over-eager ongoing-effort or semantic follow-up creation on passing mentions.** Mitigation: deterministic ongoing-effort promotion ignores status-roundup turns referencing $> 2$ unrelated project clusters without targeted mutation and requires $\ge 3$ substantive turns spanning $\ge 30$ minutes or $\ge 2$ sessions; semantic promotion requires `confidence >= 0.75` (`followup`) / `>= 0.80` (`ongoing_effort`) with an explicit `"prefer none when uncertain"` rubric and its own `coordinator_thread_followup_classifier` kill switch.
- **Legacy Claude/Codex transcript import redaction and product attribution.** Raw `~/.claude/projects/*.jsonl` files may contain historical handoff credentials, pasted secrets, or turns with no explicit product slug. Mitigation: run `DefaultConversationRedactor` fail-closed on every imported record (skipping control blocks and aborting unredactable records), record `product_source = 'unscoped'` when no product selector/path is present so unscoped historical turns still appear in full-timeline scroll-back and FTS search without polluting unrelated product filters, and key imports idempotently by `source_key`.
- **Root-turn vs. background-subagent CLI attribution race at turn boundaries.** Mitigation: attribute `PeerClass::Coordinator` RPC observations to a root turn only when the target canonical ID or `slug/T<n>` / `slug/P<n>` short ID appears in a completed root `Execute` tool call (`agent_session_id == None`).
- **Auto-resolve and inactivity defaults (`15m` post-view settle, `2h` follow-up quiet, `72h` inactivity, perpetual `0d` history retention).** Every closed or expired thread remains searchable and filterable in `"Closed"` with its history intact unless retention is set, and the inactivity and retention periods are engine settings.

## Proposed implementation task breakdown

Breakdown size: 12 entries (12 in-scope, 0 deferred) — Twelve entries (12 in-scope, 0 deferred) ordered around two prerequisite perpetual-history rows (`Persist perpetual coordinator chat history and import existing session transcripts` and `Add cross-session scroll-back and session dividers to the macOS coordinator chat`), five core thread rows forming the first shippable deterministic slice (WorkDb thread storage, CoordinatorChat wire contract plus thread and thread-filtered history RPC serving, Tier 1 auto-attribution reconciler, product-scoped macOS Threads pane, and inline badges with cross-session timeline filtering), and five post-slice rows covering the coordinator CLI/session-start brief, Tier 2 one-shot follow-up classification, Trigger-3 ongoing-effort promotion with project linkage and cross-session backfill, per-trigger lifecycle/effort-following sweep, and runtime integer-setting transport with Interactive Coordinator settings controls. Splitting WorkDb thread storage from the breaking CoordinatorChat wire/RPC extension and splitting the lifecycle sweep from the runtime integer-setting transport keeps every entry at one reviewable capability boundary with compile-complete file lists at 10-24 estimated files (within the 25-file planner cap and 30-file PR limit) and 750-1,250 changed lines.

### Persist perpetual coordinator chat history and import existing session transcripts

Land the prerequisite engine-owned perpetual coordinator history capability in `WorkDb` (`state.db`) while leaving `GenerationStore` (`wire.jsonl` / `intent.jsonl`) as a 14-day / 256 MiB raw ACP wire flight recorder. Archive reduced, credential-redacted `CoordinatorChatItem` records (`item_uid`), turn spans (`turn_uid`), per-product memberships (`selected_product_state` at `Send` time plus explicit work-item/product mentions), and session/reset/compaction provenance (`spawn_token`, `CoordinatorStartReason`, `handoff_write_id`, keeping `coordinator.handoff` strictly as the proactive model-facing rolling brief). Ship cursor-paginated `CoordinatorChatOperation::FetchHistory { before_cursor, product_id, limit }` returning `CoordinatorChatHistoryPage { items, session_dividers, next_cursor }` without `thread_id` or `item_threads` (the thread domain types and tables do not exist yet; those fields and server-side thread filtering are added once thread storage lands). Keep `boss-engine-coordinator-chat` free of any `boss-work-db` dependency: `coordinator-chat/src/history_import.rs` parses and fail-closed redacts surviving `coordinator-chat/<generation_id>/` directories plus existing Claude (`~/.claude/projects/<encoded-cwd>/*.jsonl`) and Codex (`rollout-*.jsonl`) transcripts into plain imported records that `app/coordinator_history.rs` attributes to products and persists idempotently into `WorkDb` on startup behind `coordinator_persistent_history`.

Task kind: project_task

Major deliverables:

1. Independent UTC `WorkDb` migration creating `coordinator_history_sessions`, `coordinator_history_turns`, `coordinator_history_turn_products`, `coordinator_history_items`, and `coordinator_history_fts`, plus the default-on `coordinator_persistent_history` feature flag and durable media directory `<state_root>/coordinator-chat-media/`.
2. Live turn archival from `ChatService` into `WorkDb` (fail-closed `CredentialRedactor` and `DefaultConversationRedactor` scrubbing, omission of handoff authorization/reset control prompts, session/reset/compaction boundary metadata with `handoff_write_id`, per-product turn tagging, and perpetual default retention while `GenerationStore` keeps 14-day/256 MiB raw wire pruning) plus cursor-paginated `CoordinatorChatOperation::FetchHistory { before_cursor, product_id, limit }` returning `CoordinatorChatHistoryPage` without `thread_id` or `item_threads`.
3. SQLite-free transcript importer (`coordinator-chat/src/history_import.rs`) parsing and fail-closed redacting surviving `<state_root>/coordinator-chat/<generation_id>/` directories, Claude Code coordinator transcripts (`~/.claude/projects/<encoded-cwd>/*.jsonl`), and Codex rollout transcripts (`rollout-*.jsonl`) into plain records persisted idempotently by `app/coordinator_history.rs` on startup, with redaction and pagination tests.
   Likely changed files:

- `tools/boss/protocol/src/types/coordinator_chat.rs`
- `tools/boss/protocol/src/wire/coordinator_chat.rs`
- `tools/boss/protocol/src/wire.rs`
- `tools/boss/protocol/src/wire/coordinator_chat_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_persistent_history.rs` (new)
- `tools/boss/engine/work-db/src/schema_coordinator_history.rs` (new)
- `tools/boss/engine/work-db/src/coordinator_history.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/coordinator-chat/src/history_import.rs` (new)
- `tools/boss/engine/coordinator-chat/src/lib.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/coordinator_history.rs` (new)
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_history.rs` (new)
- `tools/boss/engine/app/src/app/tests.rs`
  Estimated size: ~24 files / ~1250 changed lines

Reasoning: Establishes the durable cross-session, per-product coordinator history substrate (and SQLite-free transcript importer) as an early prerequisite ahead of thread storage and UI scroll-back so thread item tags, retroactive backfill, and ongoing-effort threads reference perpetual WorkDb items rather than 14-day pruned wire journals; ships FetchHistory without thread_id or item_threads until thread storage and wire extensions land.
Scope: in-scope
Effort: large
Dependencies: none

### Add cross-session scroll-back and session dividers to the macOS coordinator chat

Entry condition: `Persist perpetual coordinator chat history and import existing session transcripts` has merged (may run in parallel with `Persist coordinator thread model and WorkDb storage`, `Extend CoordinatorChat wire contract and serve thread and thread-filtered history RPCs`, and `Auto-create and tag threads from work items, background agents, and chat RPCs`). Stop discarding earlier chat items when `CoordinatorChatFetchOutcome.generation` advances across a coordinator restart, reset, 150k-token rotation, or Claude/Codex switch; load the initial recent cross-session page alongside live generation items and fetch older pages via `FetchHistory` as the owner scrolls near the top of `CoordinatorChatPanel`, preserving scroll anchor offset and rendering subtle session-boundary and compaction dividers.

Task kind: project_task

Major deliverables:

1. Wire request senders and parsers for cursor-paginated `CoordinatorChatOperation::FetchHistory` in `app-macos` (`EngineClient+Requests.swift`, `EngineClient+Parsers.swift`) supporting full-timeline and active-product history pages.
2. Cross-session transcript hydration and top-of-scroll pagination in `CoordinatorChatModel` and `CoordinatorChatScrollFollowing` so coordinator resets, restarts, size rotations, driver switches, and compactions preserve prior history without viewport jumps.
3. Compact session-boundary (`New coordinator session`, driver, start reason, handoff status) and context-compaction dividers in `CoordinatorChatPanel`, verified with unit tests and quiet `--capture-to` before/after screenshots (`boss attach --caption`).
   Likely changed files:

- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatPanel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatMessageViews.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatScrollFollowing.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/BossCoordinatorChatCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatHistoryScrollbackTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`
  Estimated size: ~10 files / ~750 changed lines

Reasoning: Delivers user-visible cross-session chat scroll-back immediately on top of durable engine history in parallel with engine thread storage and reconciliation, and establishes the multi-session transcript model that thread filtering builds on.
Scope: in-scope
Effort: medium
Dependencies: Persist perpetual coordinator chat history and import existing session transcripts

### Persist coordinator thread model and WorkDb storage

Entry condition: `Persist perpetual coordinator chat history and import existing session transcripts` has merged. Define the additive `boss-protocol` thread domain types (`CoordinatorThreadSummary`, `CoordinatorThreadStatus`, `CoordinatorThreadCreationTrigger`, `CoordinatorThreadLink`, `CoordinatorChatItemThreadTags`) with zero breaking changes to existing `CoordinatorChat` wire enums, register the default-on `coordinator_threads` runtime kill switch, and land the UTC SQLite migration (`YYYYMMDD_HHMM_coordinator_threads`) and query layer in `boss-work-db`. Reference durable `item_uid` and `turn_uid` records in `coordinator_history_items` / `coordinator_history_turns` so tagged thread correspondence survives raw `GenerationStore` pruning indefinitely.

Task kind: project_task

Major deliverables:

1. Additive protocol domain types (`CoordinatorThreadSummary`, `CoordinatorThreadStatus`, `CoordinatorThreadCreationTrigger` covering `subagent`, `work_item`, `followup`, `ongoing_effort`, and `manual`, `CoordinatorThreadLink`, `CoordinatorChatItemThreadTags`) in `boss-protocol` and the default-on `coordinator_threads` feature flag.
2. Independent UTC `WorkDb` migration creating `coordinator_threads`, `coordinator_thread_products`, `coordinator_thread_links`, and `coordinator_thread_items` keyed to durable `coordinator_history_items(item_uid)` and `coordinator_history_turns(turn_uid)` (including reserved `session_mode` and `fork_generation_id` columns).
3. `WorkDb` CRUD, task revision-chain-root (`parent_task_id`) and project lineage normalization, multi-product and closed-search queries, deterministic work-item and project `status_line` projection, and migration/upgrade unit tests.
   Likely changed files:

- `tools/boss/protocol/src/types/coordinator_threads.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_threads.rs` (new)
- `tools/boss/engine/work-db/src/schema_coordinator_threads.rs` (new)
- `tools/boss/engine/work-db/src/coordinator_threads.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/tests/coordinator_threads_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
  Estimated size: ~12 files / ~800 changed lines

Reasoning: Isolates the durable WorkDb thread schema, durable history-item foreign keys, lineage-root query layer, and additive domain types from the breaking CoordinatorChat wire-contract fan-out (~12 files / ~800 lines vs ~29 files combined, which would exceed the 25-file planner cap).
Scope: in-scope
Effort: medium
Dependencies: Persist perpetual coordinator chat history and import existing session transcripts

### Extend CoordinatorChat wire contract and serve thread and thread-filtered history RPCs

Entry condition: `Persist coordinator thread model and WorkDb storage` has merged. Extend the multiplexed `CoordinatorChat` wire contract (`CoordinatorChatOperation`, `CoordinatorChatOutcome`, `CoordinatorChatFetchOutcome`, `CoordinatorChatHistoryPage`, `CoordinatorChatTopicUpdate`) in one pass without adding new top-level `FrontendRequest` fan-out, updating `request_contract.rs` and every compile-required Rust exhaustive match and struct literal across `protocol`, `coordinator-chat`, `app`, `core`, and `worker-policy`. Implement the server-side thread filter (`FetchHistory { thread_id }`) and batch `item_threads` lookup in `work-db/src/coordinator_history.rs` and `app/coordinator_history.rs`, hydrate `threads` and `item_threads` on live `Fetch`, serve `ListThreads` / `CloseThread` / `ReopenThread` / `MarkThreadSeen`, and handle `Send { active_thread_id }` active-filter reopen and tagging behind `coordinator_threads`.

Task kind: project_task

Major deliverables:

1. Multiplexed `CoordinatorChat` wire extensions (`FetchHistory { thread_id }`, `CoordinatorChatHistoryPage { item_threads }`, `Send { active_thread_id }`, `ListThreads`, `CloseThread`, `ReopenThread`, `MarkThreadSeen`, `CoordinatorChatFetchOutcome { threads, item_threads }`, `CoordinatorChatTopicUpdate::Threads`) plus `request_contract.rs` and all compile-required caller/test literal updates across `protocol`, `coordinator-chat`, `app`, `core`, and `worker-policy`.
2. Server-side thread filtering (`FetchHistory { thread_id }`) and batch `item_threads` population on historical pages in `work-db/src/coordinator_history.rs` and `app/coordinator_history.rs`, returning both single-thread cross-session timelines and historical item badges for full-timeline scroll-back.
3. Engine RPC serving for `ListThreads`, `CloseThread`, `ReopenThread`, `MarkThreadSeen`, live `Fetch` thread/tag hydration, and `Send { active_thread_id }` active-filter reopen/tagging in `app/coordinator_chat.rs` behind `coordinator_threads` (publishing `CoordinatorChatTopicUpdate::Threads` on mutations), with `WorkDb` and socket RPC tests.
   Likely changed files:

- `tools/boss/protocol/src/wire/coordinator_chat.rs`
- `tools/boss/protocol/src/wire.rs`
- `tools/boss/protocol/src/wire/coordinator_chat_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/coordinator-chat/src/service/actor.rs`
- `tools/boss/engine/coordinator-chat/tests/service.rs`
- `tools/boss/engine/work-db/src/coordinator_history.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/coordinator_history.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_history.rs`
- `tools/boss/engine/app/src/app/tests/background_confinement.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_reset/chat.rs`
- `tools/boss/engine/core/tests/coordinator_chat_live.rs`
- `tools/boss/engine/core/tests/coordinator_chat_handoff_live.rs`
- `tools/boss/engine/worker-policy/src/tests.rs`
  Estimated size: ~19 files / ~1000 changed lines

Reasoning: Groups the breaking CoordinatorChat wire extensions, their repo-wide compile-required call-site updates, and the live WorkDb-backed serving of FetchHistory { thread_id } with item_threads plus ListThreads/CloseThread/ReopenThread/MarkThreadSeen into one cohesive protocol/RPC row (~19 files / ~1,000 lines) with zero dead wire fields and clear ownership of server-side thread-filtered history.
Scope: in-scope
Effort: medium
Dependencies: Persist coordinator thread model and WorkDb storage

### Auto-create and tag threads from work items, background agents, and chat RPCs

Entry condition: `Extend CoordinatorChat wire contract and serve thread and thread-filtered history RPCs` has merged. Expose pure `TurnSpan` and subagent/root-tool attribution snapshots from `engine/coordinator-chat` (keeping `ConversationReducer` free of SQLite dependencies, recording `active_thread_id` on `Send` in `IntentLog`, and injecting the one-line active-filter prompt context header on wire dispatch). Build the deterministic Tier 1 thread reconciler in `engine/app`: auto-create and tag threads on background subagent spawns and `TaskNotification`/`Peer` completion turns, correlate root-turn `PeerClass::Coordinator` RPCs (`CreateProject`, `RequestExecution`, single started `CreateTask` vs. latent anchors for batch/queued filings) without background-subagent cross-contamination, match explicit short-id mentions and promote matched latent anchors across durable history, handle multi-product membership and `'ambient_selection'` re-homing, emit zero-token tagged `ChatService::append_notice` lines archived in perpetual history on tracked work-item completion or open human `OperatorQuestion` transitions, and verify end-to-end auto-tagged turns appear in live pushes and `FetchHistory { thread_id }` pages.

Task kind: project_task

Major deliverables:

1. Pure `TurnSpan` projection and crash-safe `Send { active_thread_id }` `IntentLog`/`TurnQueue` wire-context header plumbing in `boss-engine-coordinator-chat`.
2. Deterministic Tier 1 thread reconciler in `engine/app` covering background subagent spawns/completions, root-turn `PeerClass::Coordinator` work-item RPC correlation, latent batch/queued anchors on `coordinator_history_turns`, explicit short-id promotion, and cross-product scoping.
3. Work-item completion and `Needs Attention` reconciliation hooks (`publish_work_invalidation` and `BrokerExecutionPublisher`) emitting tagged `ChatService::append_notice` items into live chat and perpetual history plus `CoordinatorChatTopicUpdate::Threads` pushes, with socket integration tests.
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
- `tools/boss/engine/rpc-work-catalog/src/projects.rs`
- `tools/boss/engine/app/src/app/executions.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_threads.rs` (new)
- `tools/boss/engine/app/src/app/tests.rs`
  Estimated size: ~18 files / ~1150 changed lines

Reasoning: Delivers the complete deterministic Tier 1 engine thread pipeline — pure TurnSpan projection, IntentLog active-filter prompt header, subagent and root-turn Coordinator RPC attribution, latent batch-chore anchors, zero-token work-item completion notices, and live CoordinatorChat topic updates — as one end-to-end engine capability that unblocks the macOS Threads UI, CLI, and classifier tracks in parallel.
Scope: in-scope
Effort: large
Dependencies: Extend CoordinatorChat wire contract and serve thread and thread-filtered history RPCs

### Build the product-scoped Threads pane in the macOS coordinator panel

Entry condition: `Add cross-session scroll-back and session dividers to the macOS coordinator chat` and `Auto-create and tag threads from work items, background agents, and chat RPCs` have merged (may run in parallel with `Expose coordinator thread CLI verbs and session-start thread brief` and `Detect semantic follow-up turns and refine thread titles via UtilityModel`). Decode `CoordinatorThreadSummary`, `CoordinatorChatItemThreadTags`, and `CoordinatorChatTopicUpdate.threads` in `app-macos`, bind `ChatViewModel.selectedProduct?.id` into `CoordinatorChatModel` so switching products scopes the visible threads list instantaneously (including multi-product threads with `+ <slug>` badges), and mount `CoordinatorThreadsPane` at the top of `CoordinatorChatPanel`.

Task kind: project_task

Major deliverables:

1. Wire parsers, request senders (`ListThreads`, `CloseThread`, `ReopenThread`, `MarkThreadSeen`), and product-scoped thread state in `CoordinatorChatModel` respecting the live `threads_enabled` kill-switch state.
2. `CoordinatorThreadsPane` and `"Closed"` search/reopen popover mounted at the top of `CoordinatorChatPanel`, with empty collapse, 3.5-row height cap, multi-product pills, work-item and project reveal chips, and manual close.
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

Reasoning: Ships a standalone, screenshot-verifiable macOS capability — decoding live thread summaries, scoping the top Threads pane to the active product, revealing linked work items/projects, closing/reopening threads, and searching closed threads — while keeping combined app-macos thread UI changes (~1,850 lines across pane and timeline filtering) split below the 1,500-line per-PR cap.
Scope: in-scope
Effort: medium
Dependencies: Add cross-session scroll-back and session dividers to the macOS coordinator chat, Auto-create and tag threads from work items, background agents, and chat RPCs

### Add chat message thread badges, timeline filtering, and scroll preservation

Entry condition: `Build the product-scoped Threads pane in the macOS coordinator panel` has merged. Render clickable multi-thread pill badges on `Operator`, `Coordinator`, `Peer`/`TurnSource`, and `Notice` cards plus linked-thread badges inside `CoordinatorChatBackgroundAgentsPopover`; wire `activeFilterThreadID` selection from pane rows and message pills (auto-clearing when switching to a product that does not own the filtered thread); filter `transcriptItems` seamlessly across perpetual cross-session history (`FetchHistory { thread_id }` with decoded historical `item_threads`) and the live generation while passing `active_thread_id` on `Send`; preserve unfiltered scroll position and suppress off-filter `scrollVersion` jumps; render the off-filter `WaitingForPermission` safety banner and `"Show in full chat"` context jump; and report `MarkThreadSeen` when viewing a thread's latest items.

Task kind: project_task

Major deliverables:

1. Clickable multi-thread (`M:N`) badges on message, subagent-report, notice, and background-agents-popover rows, plus `"Show in full chat"` anchored jump across durable cross-session history.
2. Timeline filtering (`transcriptItems` hydrated across earlier sessions via `FetchHistory { thread_id }` and decoded `item_threads` plus live items, `streamingDisplay`, `outgoing`, sticky filter/closed-thread banner, off-filter pending-permission banner, and `Send` `active_thread_id` tagging) with `MarkThreadSeen` reporting.
3. Unfiltered scroll-anchor preservation, off-filter `scrollVersion` isolation in `CoordinatorChatModel` / `CoordinatorChatScrollFollowing`, unit tests, and `--capture-to` before/after screenshots (`boss attach --caption`) across unfiltered badged chat, multi-session filtered threads, and off-filter permission warning states.
   Likely changed files:

- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatPanel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatMessageViews.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatTurnSource.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatBackgroundAgents.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorThreadsPane.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatScrollFollowing.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/BossCoordinatorChatCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatThreadFilterTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`
  Estimated size: ~13 files / ~900 changed lines

Reasoning: Completes the first shippable end-to-end slice — inline M:N message pills, cross-session filtered transcript projection over server-filtered perpetual history, unfiltered scroll-anchor restoration, off-filter permission safety banner, and MarkThreadSeen reporting — serialized after the Threads pane entry because both substantially co-edit CoordinatorChatModel.swift, CoordinatorChatPanel.swift, and BossCoordinatorChatCapture.swift.
Scope: in-scope
Effort: medium
Dependencies: Build the product-scoped Threads pane in the macOS coordinator panel

### Expose coordinator thread CLI verbs and session-start thread brief

Entry condition: `Auto-create and tag threads from work items, background agents, and chat RPCs` has merged (touches files disjoint from `CoordinatorChat/*.swift` and the classifier crate, so it may run in parallel with the macOS UI tasks and the follow-up classifier task). Add one consolidated `FrontendRequest::CoordinatorThreads { operation }` / `FrontendEvent::CoordinatorThreadsResult` RPC gated to interactive `PeerClass::Coordinator` and human terminal callers (refused to `Worker`, `Progression`, and `BackgroundCoordinator`). Implement `boss coordinator thread` (`list`, `show` with redacted perpetual-history excerpts across sessions, `tag`, `untag`, `rename`, `close`, `reopen`) in `tools/boss/cli/src/coordinator.rs`, inject an engine-rendered `## Active coordinator threads` section into `coordinator_tmux/session_start.rs` alongside `coordinator.handoff`, and add non-bookkeeping thread guidance to `CoordinatorInstructions.swift` for both Claude and Codex.

Task kind: project_task

Major deliverables:

1. Multiplexed `CoordinatorThreads` wire request/event, tier-policy confinement (denying `Worker`, `Progression`, and `BackgroundCoordinator`), and `engine/app` handler reading redacted cross-session `show` excerpts from perpetual `WorkDb` history.
2. `boss coordinator thread` CLI subcommands (`list`, `show`, `tag`, `untag`, `rename`, `close`, `reopen`) defaulting `list` to `GetSelectedProduct`.
3. `## Active coordinator threads` injection in `coordinator_tmux/session_start.rs` (complementing `coordinator.handoff`) and Claude/Codex guidance in `CoordinatorInstructions.swift`, with CLI, tier-matrix, and prompt tests.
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
- `tools/boss/engine/rpc-session-queue/src/frontend_event_kind.rs`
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

Entry condition: `Auto-create and tag threads from work items, background agents, and chat RPCs` has merged (may run in parallel with the macOS UI tasks and `Expose coordinator thread CLI verbs and session-start thread brief`). Create `tools/boss/engine/coordinator-thread-classifier` (mirroring `tools/boss/engine/comment-classifier` with minimal Bazel visibility), add `UtilityTask::CoordinatorThread` (defaulting to Haiku 4.5, override `BOSS_UTILITY_MODEL_COORDINATOR_THREAD`), and register the default-on `coordinator_thread_followup_classifier` kill switch. Run detached post-turn classification only on unlinked human root turns against open/recent threads and recent unthreaded `coordinator_history_turns` (all prompt inputs nonce-fenced as data) to attach conversational continuations, promote earlier one-shot Q&A or batch-filed chores into a new Trigger-2 `followup` thread with retroactive tagging, and perform one-time title refinement on generic `'seed'` subagent titles.

Task kind: project_task

Major deliverables:

1. `boss-engine-coordinator-thread-classifier` crate, `UtilityTask::CoordinatorThread` in `boss-engine-utility-model`, and the default-on `coordinator_thread_followup_classifier` feature flag.
2. Detached post-turn Trigger-2 follow-up classification (`none` / `attach_existing` / `promote_prior_turns` at `confidence >= 0.75`) over durable `coordinator_history_turns` with retroactive `coordinator_thread_items` tagging and live `CoordinatorChatTopicUpdate::Threads` pushes.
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
- `tools/boss/engine/app/src/app/tests.rs`
  Estimated size: ~14 files / ~900 changed lines

Reasoning: Isolates the Tier 2 LLM inference surface in its own minimal-visibility boss-engine-coordinator-thread-classifier crate with its own runtime kill switch (coordinator_thread_followup_classifier), keeping keyless deterministic Tier 1 threads independent and testable without external model calls.
Scope: in-scope
Effort: medium
Dependencies: Auto-create and tag threads from work items, background agents, and chat RPCs

### Promote ongoing-effort threads with project linkage and cross-session history backfill

Entry condition: `Add chat message thread badges, timeline filtering, and scroll preservation` and `Detect semantic follow-up turns and refine thread titles via UtilityModel` have merged. Implement Trigger 3 (`creation_trigger = 'ongoing_effort'`): model threads as separate `coordinator_threads` objects linked `M:N` via `coordinator_thread_links` to `0`, `1`, or multiple projects and companion chores while coalescing onto a canonical open thread per primary `project_id`. Promote an `ongoing_effort` thread when an effort cluster accumulates `>= 3` substantive coordination turns spanning `>= 30` minutes or `>= 2` coordinator sessions (ignoring passing mentions in multi-project status roundups where `> 2` project clusters appear without targeted mutation or primary prompt focus), or when `UtilityTask::CoordinatorThread` matches `>= 3` substantive turns (`confidence >= 0.80`) on a pre-project technical topic. On promotion or project linking, backfill all earlier relevant turns across perpetual history (`tag_source = 'engine_backfill'`) so the entire multi-session correspondence appears in one place.

Task kind: project_task

Major deliverables:

1. Deterministic sustained-coordination promotion for `ongoing_effort` threads (`>= 3` substantive root turns on the same `Project` lineage — project, design task, child tasks, design doc, or PRs — spanning `>= 30` minutes or `>= 2` coordinator sessions, excluding multi-project passing-mention roundups, with canonical primary-project coalescing and in-place upgrade of open project threads) plus Tier 2 semantic ongoing-effort topic promotion (`>= 3` substantive turns at `confidence >= 0.80` for pre-project or cross-project/chore efforts).
2. Retroactive cross-session backfill (`tag_source = 'engine_backfill'`) querying perpetual `coordinator_history_turns` and `coordinator_history_fts` across imported and prior sessions to attach all earlier turns referencing the effort's projects, tasks, PRs, design doc, or matched topic anchors from before the thread formed.
3. Flexible `M:N` project/chore thread linkage (`0`, `1`, or multiple projects and companion chores per thread) and aggregate project `status_line` updates across child-task PR completions without prematurely transitioning open efforts to `reported`, with multi-session promotion and backfill tests.
   Likely changed files:

- `tools/boss/engine/work-db/src/coordinator_history.rs`
- `tools/boss/engine/work-db/src/coordinator_threads.rs`
- `tools/boss/engine/work-db/src/tests/coordinator_ongoing_efforts_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/coordinator-thread-classifier/src/lib.rs`
- `tools/boss/engine/app/src/app/coordinator_threads.rs`
- `tools/boss/engine/app/src/app/ongoing_effort_threads.rs` (new)
- `tools/boss/engine/rpc-work-catalog/src/projects.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests/ongoing_effort_threads.rs` (new)
- `tools/boss/engine/app/src/app/tests.rs`
  Estimated size: ~13 files / ~950 changed lines

Reasoning: Sequences the third thread kind (ongoing-effort threads) directly after the first shippable slice and classifier crate so deterministic project-cluster promotion, anti-noise passing-mention filtering, semantic topic clustering, M:N project linkage, and cross-session backfill build cleanly on perpetual history and filtered multi-session chat.
Scope: in-scope
Effort: large
Dependencies: Add chat message thread badges, timeline filtering, and scroll preservation, Detect semantic follow-up turns and refine thread titles via UtilityModel

### Manage per-trigger thread resolution, effort-following lifecycle, and inactivity sweep

Entry condition: `Promote ongoing-effort threads with project linkage and cross-session history backfill` has merged. Register `coordinator.thread_inactivity_hours` (default `72`, min `1`, max `720`), `coordinator.ongoing_effort_inactivity_days` (default `14`, min `1`, max `90`), and `coordinator.history_retention_days` (default `0` = perpetual, min `0`, max `3650`) in `boss-engine-settings`'s `INT_REGISTRY` so they are immediately readable via `SettingsStore::get_int`. Implement the per-trigger automatic resolution rules across `subagent`, `work_item`, `followup`, and `ongoing_effort` (ensuring `ongoing_effort` threads remain `active` throughout open multi-week projects while child tasks come and go, resolving only after every linked project and work item reaches terminal status and is viewed) and wire `thread_lifecycle_sweep` onto `spawn_sweep_loop` every 60 seconds.

Task kind: project_task

Major deliverables:

1. Registered bounded integer settings `coordinator.thread_inactivity_hours`, `coordinator.ongoing_effort_inactivity_days`, and `coordinator.history_retention_days` in `boss-engine-settings` (`INT_REGISTRY`, read dynamically via `SettingsStore::get_int`).
2. Per-trigger resolution state machine across all four triggers: `subagent` and `work_item` (`reported -> resolved` once `last_seen_at >= reported_at` plus 1 unrelated turn or 15m quiet time), `followup` Q&A (2 unrelated turns or 2h quiet time), and effort-following `ongoing_effort` (stays `active` while any linked `Project` or child task is open/non-terminal, enters `reported -> resolved` only after all linked projects and tasks finish and are viewed, and uses `ongoing_effort_inactivity_days` only when unlinked).
3. Periodic `thread_lifecycle_sweep` on `spawn_sweep_loop` (every 60s) expiring inactive threads and enforcing optional non-zero history retention while honoring linked work-item execution progress in `last_activity_at`, with deterministic clock tests covering all four trigger lifecycles.
   Likely changed files:

- `tools/boss/engine/settings/src/lib.rs`
- `tools/boss/engine/work-db/src/coordinator_threads.rs`
- `tools/boss/engine/work-db/src/coordinator_history.rs`
- `tools/boss/engine/core/src/thread_lifecycle_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/coordinator_threads.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_thread_lifecycle.rs` (new)
- `tools/boss/engine/app/src/app/tests.rs`
  Estimated size: ~10 files / ~750 changed lines

Reasoning: Consolidates automatic settle, effort-following project lifecycle, inactivity expiry, and optional history retention behind the existing INT_REGISTRY / SettingsStore::get_int mechanism (~10 files / ~750 lines), leaving the cross-stack runtime integer-setting protocol and macOS Settings UI in its own focused entry.
Scope: in-scope
Effort: medium
Dependencies: Promote ongoing-effort threads with project linkage and cross-session history backfill

### Add runtime integer-setting transport and Coordinator inactivity and retention controls

Entry condition: `Manage per-trigger thread resolution, effort-following lifecycle, and inactivity sweep` has merged. Today `boss-engine-settings` only exposes `SettingsStore::get_int` at engine start, `SettingsList` carries only booleans and strings, `SetSetting` has no integer payload, and `app-macos` has no integer-setting decoding or sending. Build the full runtime integer-setting pipeline end-to-end across `boss-engine-settings` (`IntSettingSnapshot`, `is_int_setting`, validated atomic `set_int`, `snapshot_int_settings`), `boss-protocol` (`IntSettingSnapshot`, `SettingsList.int_settings`, `SetSetting.int_value`, `SettingSet.int_value`), `engine/app` (`handle_get_settings` and `handle_set_setting`), and `app-macos` (`EngineIntSetting`, `EngineEvent`, `EngineClient`, `EngineClient+Parsers`, `EngineClient+Requests`, `ChatViewModel` integer-setting state), and render the three Coordinator thread-inactivity and history-retention controls (`coordinator.thread_inactivity_hours`, `coordinator.ongoing_effort_inactivity_days`, `coordinator.history_retention_days`) in the Interactive Coordinator section of `SettingsView.swift` (`WorkerSettingsPane`).

Task kind: project_task

Major deliverables:

1. Engine integer-setting persistence and wire transport: `IntSettingSnapshot`, `SettingsStore::is_int_setting` / `set_int` (clamped/validated against `[min, max]`, atomic TOML write) / `snapshot_int_settings`, protocol `SettingsList.int_settings` / `SetSetting.int_value` / `SettingSet.int_value`, and `engine_meta.rs` handlers with wire and RPC round-trip tests.
2. macOS integer-setting client and ViewModel plumbing (`EngineIntSetting`, `EngineEvent`, `EngineClient`, `EngineClient+Parsers`, `EngineClient+Requests`, `ChatViewModel`, `ChatViewModel+Settings`, `ChatViewModel+EventHandling`) handling snapshots, correlated `work_error` validation rejections, and disconnect settlement without optimistic mutation.
3. Interactive Coordinator controls in `SettingsView.swift` (`WorkerSettingsPane`) for thread inactivity hours, ongoing-effort dormancy days, and history retention days (`0 = Keep forever`), verified with `CoordinatorSettingsTests.swift` and quiet `--capture-to` before/after screenshots (`boss attach --caption`).
   Likely changed files:

- `tools/boss/engine/settings/src/lib.rs`
- `tools/boss/protocol/src/wire/snapshot_wire.rs`
- `tools/boss/protocol/src/wire.rs`
- `tools/boss/protocol/src/wire/requests_tail.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/wire/editorial_controls_tests.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/app/src/app/tests/engine_pool_config.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/EngineClient.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+Settings.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorSettingsTests.swift`
  Estimated size: ~20 files / ~850 changed lines

Reasoning: Gives the missing integer-setting protocol, engine RPC, and SwiftUI settings plumbing its own focused entry (~20 files / ~850 lines) instead of overloading the lifecycle sweep PR (~28 files combined), and wires it directly to live consumers already reading those settings on every 60-second sweep.
Scope: in-scope
Effort: medium
Dependencies: Manage per-trigger thread resolution, effort-following lifecycle, and inactivity sweep

Non-blocking merge-order hints:

- Add cross-session scroll-back and session dividers to the macOS coordinator chat / Persist coordinator thread model and WorkDb storage: Parallel tracks after `Persist perpetual coordinator chat history and import existing session transcripts`; disjoint Swift vs. Rust surfaces with no overlapping files.
- Expose coordinator thread CLI verbs and session-start thread brief / Detect semantic follow-up turns and refine thread titles via UtilityModel: Parallel tracks after `Auto-create and tag threads from work items, background agents, and chat RPCs`; if the CLI entry adds query or mutation helpers to `tools/boss/engine/work-db/src/coordinator_threads.rs` or `tools/boss/engine/app/src/app/coordinator_threads.rs`, rebase whichever branch merges second to retain both sets of helpers.
- Expose coordinator thread CLI verbs and session-start thread brief / Promote ongoing-effort threads with project linkage and cross-session history backfill: Parallel tracks; if both are in flight simultaneously and touch `tools/boss/engine/work-db/src/coordinator_threads.rs` or `tools/boss/engine/app/src/app.rs`, rebase the later branch cleanly without dropping CLI or ongoing-effort helpers.
