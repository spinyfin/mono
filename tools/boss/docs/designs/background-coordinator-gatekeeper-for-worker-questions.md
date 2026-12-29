# Background coordinator: an unattended coordinator gatekeeper between workers and human question cards

- Date: 2026-12-03
- Status: Design for review. Ships inert behind `background_coordinator = false` until end-to-end acceptance completes and the repo owner enables it.
- Scope: `tools/boss/protocol`, `tools/boss/engine`, `tools/boss/cli`, `tools/boss/app-macos`.
- Related designs: [Needs Attention](needs-attention-blocked-workers-ask-the-operator-a-typed-question-on-the-kanban.md), [Worker proposal API](worker-proposal-api-replace-fragile-worker-to-engine-seams.md), [Native coordinator chat](native-swiftui-coordinator-chat-panel.md), [Task persistence and progression](task-persistence-parking-and-autonomous-progression.md), [Forced dispatch while paused](operator-forced-dispatch-while-dispatch-is-paused.md).
- Related operational contracts: [Coordinator session handoff](../coordinator-session-handoff.md), [Per-product coordinator guidance](../coordinator-product-guidance.md), [Owner answers](../owner-answers.md), [Attention lifecycle](../attention-lifecycle.md), [Per-run token usage](../run-token-usage.md), [BOSS_COORDINATOR.md](../../../../BOSS_COORDINATOR.md).

The central bet is that worker questions and blockers should no longer reach the repo owner directly by default: an unattended, coordinator-privileged session ("the background coordinator") intercepts them first, handles coordinator-solvable brief defects and worker questions itself, and reaches the human solely by publishing rewritten work-item question cards. Because this gives an unattended agent coordinator-level write access over untrusted worker input, human-only limits and scope caps are enforced by the engine on kernel-verified process identity rather than by prompt instructions alone, and every failure or timeout of the gatekeeper fails open to showing the question card to the human.

## Verdict

Build a second, headless coordinator session (`boss-bg-coordinator`) hosted by the engine on the existing `boss-agent-host` + `claude-agent-acp` + `ChatService` stack in `tmux`, completely separate from the interactive coordinator chat.

1. **Routing and fail-open durability.** Worker-raised questions commit durably to `operator_questions` in a new `pending_gatekeeper` state (invisible to Kanban `Needs Attention` and `work.decisions` notifications) alongside a `gatekeeper_events` row. If the background coordinator is disabled, unhealthy, rate-capped, or exceeds its evaluation deadline, the engine atomically promotes the stored question to `open` so no question is ever dropped.
2. **Full coordinator capability with engine-enforced boundaries.** The background coordinator runs with `boss` and `bossctl` access to inspect state and logs, edit briefs, answer or push back on workers, restart runs, and file prerequisite or non-blocking follow-up work. Human-only boundaries (merges, feature flags and token experiments, driver splits, dispatch-pause overrides, `critical` priority, destructive operations, and check-bypass approvals) are refused in Rust for `PeerClass::BackgroundCoordinator`.
3. **Untrusted worker evidence and scope guardrails.** Worker text is delivered inside randomized-nonce `<untrusted-worker-evidence>` fences with `crossSessionInbound: "refuse"`, automatic ACP permission denial, and engine-enforced per-event scope caps (`CreateProject` denied; at most one created item per event; `autostart = true` permitted only for an explicit `blocks` prerequisite of the asking item).
4. **Single-writer handoff sync and optimistic concurrency.** Only the interactive coordinator writes `coordinator.handoff`; the background coordinator reads it at launch and receives `write_id` deltas before turns. Background actions flow back through the durable `gatekeeper_events` / `gatekeeper_actions` ledger and separate `bg_coordinator.notes`, and any concurrent edit by the human or interactive coordinator supersedes an in-flight background mutation (`GatekeeperSupersededByOperator`).
5. **Plain-language cards, cross-item prerequisite cards, digest UI, and cost visibility.** Forwarded cards are rewritten into what is happening, what the human needs to do, and what each button does, retaining verbatim worker text in the Details sheet. Cross-item blockers attach to the prerequisite chore the background coordinator files and links affected items to. Activity is audited via a toolbar/window **Gatekeeper Digest** (never chat), and token spend (`claude-opus-5-5` at `medium` effort by default, ~$0.20–$0.25 API-equivalent per question) is reported separately in `boss cost` and the macOS Token Usage window.

## Problem and codebase findings

Workers blocked on an ambiguity or gate end their run with `boss propose done --outcome blocked --question …` ([Needs Attention](needs-attention-blocked-workers-ask-the-operator-a-typed-question-on-the-kanban.md)). Despite prompt instructions and CLI section validators (`Context:`, `Yes:`, `No:`, `Recommendation:`), cards frequently arrive steeped in worker-local context that a cold reader cannot evaluate quickly. Worse, many cards ask the human to perform coordinator work. On 2026-12-03, a worker whose brief asked it to measure per-driver coverage from production run history (`~/Library/Application Support/Boss/`, fenced off from cube workers) asked the human for a redacted export of every run's timing records; the right action was for a coordinator to query `boss cost` / logs, inline the evidence or rewrite the brief, and restart the worker.

Inspecting the current codebase surfaced four structural facts where no prior decision established the current behavior:

- **Several interactive-coordinator limits are prompt-only today.** `ServerState::classify_peer` (`tools/boss/engine/app/src/app/trust.rs`) classifies only `Worker` and `Progression`; the coordinator runs as `PeerClass::Other` with `Bash(boss *)` and `Bash(bossctl *)` pre-approved (`BossPaneModel.swift`). While `critical` priority, `archive`/`park` dispositions, and `--on-answer` actions check `actor == "human"`, the RPC handlers for `SetFeatureFlag` / `UnsetFeatureFlag` (`engine_meta.rs`), `SetDispatchPaused`, `RequestExecution` with `bypass_dispatch_pause: true` (`bossctl work start --force`) or `force: true` (`bossctl agents launch`, `executions.rs`), and plain `YesNo` / `file_count_bypass` branches of `AnswerOperatorQuestion` (`question_dedup.rs`) perform no coordinator refusal. For an interactive session watched by a human, prompt rules sufficed; for an unattended session ingesting untrusted worker text, relying on prompt rules makes worker prompt injection an authority-escalation vector.
- **In-flight worker blocker signals terminate in unread storage.** `boss propose blocked` and `boss propose effort-escalation` (plus Stop-boundary `[blocked]` and `[effort-escalation]` markers) pause auto-nudging and write `work_attention_items` rows (`worker_blocked`, `worker_escalation`) that no Kanban card surface renders as an actionable queue, waiting indefinitely until someone manually runs `bossctl probe`.
- **Progression agents cannot repair broken briefs or supply coordinator-only evidence.** `RpcTier::Progression` (`tools/boss/engine/worker-policy/src/tiers.rs`) is confined to taxonomy state/dependency moves and `SubmitProposal`; it cannot call `UpdateWorkItem` to rewrite a flawed brief and cannot run `bossctl` diagnostics. When progression hits a brief defect, its only move is to raise another `OperatorQuestion` to the human.
- **`operator_questions` assumes every card comes from a worker execution.** `operator_questions` (`tools/boss/engine/work-db/src/pr_flow.rs`) declares `execution_id TEXT NOT NULL` and `proposal_id TEXT NOT NULL`, derived from a finished worker run. Raising a coordinator-authored card on a newly filed cross-item follow-up chore (which has no execution yet) requires relaxing those two columns to nullable when `gatekeeper_event_id` is present.

## Goals

- Route parkable worker-raised questions (`boss propose done --outcome blocked --question …`, including progression-raised questions), bare worker `declared_blocked` exits, and in-flight `worker_blocked` / `effort_escalation` signals to the background coordinator first, with zero output in the human's interactive coordinator chat. Unparkable helper-run questions skip the coordinator: they are stored as a terminal withdrawn event, the typed question is filed immediately as a Notifications attention, and the coordinator is neither shown the question nor sent an informational notice.
- Give the background coordinator full coordinator capabilities (`boss` and `bossctl` reads and taxonomy/worker control, brief editing, worker probing and restarting, prerequisite and follow-up filing, product `BOSS_COORDINATOR.md` guidance) subject to the exact human-only constraints that bind the interactive coordinator.
- Enforce structurally and test adversarially that worker text never sets coordinator goals, never triggers human-only actions, and never drives runaway scope creation.
- Record every gatekeeper evaluation and every engine mutation it performs against the triggering worker signal, and expose an auditable summary digest in the macOS app and CLI (never in chat).
- Synchronize shared knowledge in both directions without clobbering human-stated facts in `coordinator.handoff` or silently overwriting concurrent interactive-coordinator edits.
- Ensure the only path from the background coordinator to the human is `operator_questions` cards — rewritten into plain language (_what's happening_, _what you need to do_, _what each button does_) with expandable provenance — including cross-item blockers attached to a filed prerequisite chore.
- Guarantee fail-open delivery: when the background coordinator is disabled, unhealthy, timed out, or loop-capped, questions reach the human's `Needs Attention` queue automatically and are never silently dropped.
- Attribute background coordinator token and dollar-equivalent usage separately in `boss cost` and the macOS app's Token Usage window.

## Non-goals

- **Replacing or posting into the interactive coordinator chat.** The human never chats with the background coordinator, and nothing it does emits messages into `CoordinatorChatPanel` or the terminal `boss-coordinator` pane.
- **Editing repository code or opening pull requests directly.** There is no `take-the-conn` break-glass mode on the background coordinator; it never leases a cube workspace, edits source files, or pushes git/jj branches.
- **Replacing deterministic sweeps or `RpcTier::Progression`.** Existing sweeps (`ci_watch`, `conflict_watch`, `orphan_sweep`, `stale_worker_sweep`) and progression runs keep handling mechanical stuck states; the background coordinator handles worker questions, brief defects, live worker signals, and questions escalated out of progression.
- **Routing non-worker human gates through the gatekeeper.** Design-doc sibling manifests (`<slug>.attentions.json`), automated PR-review scope gates (`PerItemChoice` on `pr_review_scope_decisions`), conflict architectural-mismatch merge overrides (`ForceMerge`), review-finding rejection confirmations (`pr_review_finding_dispositions`), and deterministic over-limit named splits (`over_limit_split()`, already auto-applied by the engine) bypass the background coordinator unchanged.
- **Adding a new notification or alert channel.** All human escalations use existing `operator_questions` cards on Kanban `Doing ▸ Needs Attention`, Navigator `Attention`, and `work.decisions`.

## Alternatives considered

### 1. Fresh session per question versus one supervised long-running session

**Option 1A — Spawn a fresh `claude` / ACP process per question (the `AnswerAgent` / `Progression` lifecycle).** Every `gatekeeper_events` row launches a clean process, receives a rendered brief (`CLAUDE.md` + `BOSS_COORDINATOR.md` + `coordinator.handoff` + question payload), resolves the event, and exits.

Not chosen as the primary lifecycle for three checkable reasons:

1. **Cold-start latency and burst cache-write cost.** Each fresh session pays 3–6 s of CLI/ACP startup plus a ~30k–35k token cache write ($0.15–$0.20 on Opus before any tool call) even when five sibling workers hit the same broken build rule within one minute.
2. **Loss of cross-worker working memory during bursts.** Recognizing that three consecutive workers hit the same broken Bazel rule or missing fixture — so the second and third link to the prerequisite chore created for the first — requires re-querying historical state from scratch on every spawn instead of holding recent turns in context.
3. **Self-concurrency races.** Concurrent per-question processes require external locking whenever two workers in the same project or PR chain ask questions simultaneously; `ChatService`'s single-flight `TurnQueue` already serializes turns cleanly.

_Why `Progression` and `AnswerAgent` are not disqualified by this reasoning:_ progression runs execute at 6-hour per-item cooldowns on isolated neighbourhoods, and answer agents reply to rare human comments; neither handles correlated worker bursts or maintains cross-item coordinator situational awareness. However, Option 1A's strongest property — bounding context accumulation and cross-question prompt-injection residue — **is** adopted by adding automatic **idle generation rotation** (recreating `boss-bg-coordinator` when its queue is empty and context or turn count passes a measured watermark).

### 2. Restricted triage classifier (`UtilityModel` or narrow `RpcTier`) versus full coordinator access

**Option 2 — Run a single-shot `UtilityModel` call or a restricted `RpcTier` agent that can only `answer`, `rewrite_and_forward`, or `reject`.**

Rejected because it fails the motivating real-world class of questions. Fixing the 2026-12-03 run-history incident required running `boss cost` / `bossctl`, reading `BOSS_COORDINATOR.md`'s executor gate, rewriting `tasks.description` with inlined numbers, and restarting the task via `RequestExecution`. A classifier with no `boss`/`bossctl` shell and no brief-edit/dependency/chore-creation surface can only push back on the worker (causing a hopeless retry) or forward a coordinator task to the human.

### 3. Shared read-write `coordinator.handoff` blob versus single-writer handoff plus structured ledger

**Option 3 — Grant both coordinators `boss handoff write` access to the single `metadata["coordinator.handoff"]` JSON record, merging or locking writes.**

Rejected on two load-bearing grounds:

1. **Trust-boundary contamination.** `coordinator.handoff` stores operator-stated world facts and prohibitions (_"greyarea host is shut down; do not file chores about it"_). Because the background coordinator ingests untrusted worker prose on every turn, letting it rewrite `coordinator.handoff` would allow a confused or prompt-injected background turn to weaken or erase a human prohibition that the interactive coordinator then trusts as operator-stated truth.
2. **Whole-document clobber hazard.** `boss handoff write` replaces the entire 16 KiB body (`tools/boss/engine/app/src/app/coordinator_handoff.rs`); two sessions rewriting full markdown snapshots concurrently risk dropping a fact stated seconds earlier in chat. Keeping `coordinator.handoff` strictly single-writer (interactive coordinator writes, background coordinator reads) while flowing background actions back via engine-recorded `gatekeeper_actions` and a separate `bg_coordinator.notes` key preserves provenance and eliminates write races.

### 4. Dedicated fleet-level alert banner for cross-item worker blockers

**Option 4 — Add a new non-task-bound "Coordinator Questions" banner or Notifications-window group for cross-item problems (such as a broken shared build rule).**

Rejected. The Notifications window (`AttentionsView`) is already documented as unread by the repo owner ([Needs Attention](needs-attention-blocked-workers-ask-the-operator-a-typed-question-on-the-kanban.md)), and a new chrome banner creates a second decision queue with no natural execution target when answered. Filing a prerequisite chore for the shared problem, linking each affected worker task to it via `AddDependency`, and attaching the `OperatorQuestion` card to that prerequisite chore places the decision in the single `Needs Attention` queue and automatically unblocks every waiting task via `cascade_dependents_after_prereq_status_change` once the prerequisite completes.

## Chosen approach

### Architecture overview

```text
Worker run
  ├─ boss propose done --outcome blocked --question … ──┐
  ├─ boss propose done --outcome blocked (bare) ────────┤
  └─ boss propose blocked / effort-escalation (live) ───┘
                         │
                         ▼ (atomic SQLite Immediate tx)
        ┌────────────────────────────────────────────┐
        │ WorkDb: gatekeeper_events (queued)         │
        │ + operator_questions (pending_gatekeeper)  │
        │ + tasks.blocked_reason=awaiting_gatekeeper │
        └────────┬──────────────────────────┬────────┘
                 │ healthy & within caps    │ flag off / down / timeout / loop cap
                 ▼                          ▼
   ┌───────────────────────────┐   ┌──────────────────────────────────────┐
   │ BgCoordinatorDispatcher   │   │ Atomic fail-open passthrough         │
   │ nonce-fenced prompt       │   │ pending_gatekeeper → open            │
   │ + delta handoff injection │   │ blocked_reason → awaiting_operator_  │
   └─────────────┬─────────────┘   │ answer (card shown on Kanban)        │
                 ▼                 └──────────────────────────────────────┘
   ┌───────────────────────────┐
   │ tmux: boss-bg-coordinator │  (engine-owned <state_root>/bg-coordinator/)
   │ boss-agent-host           │  crossSessionInbound: "refuse"
   │  └─ claude-agent-acp      │  ACP request_permission → auto-deny
   └─────────────┬─────────────┘  PreToolUse guard on Bash/Edit/Write
                 │ boss / bossctl over engine.sock (PeerClass::BackgroundCoordinator)
                 ▼
   ┌──────────────────────────────────────────────────────────────────────┐
   │ Engine RPC + Guarded Mutation Layer                                  │
   │ • Refuses merges, flags/experiments, pause overrides, CreateProject, │
   │   critical priority, and human-card / bypass AnswerOperatorQuestion  │
   │ • Enforces active gk_id causality, <=1 created item, CAS vs Picard   │
   │ • Appends gatekeeper_actions audit rows                              │
   │ • boss gatekeeper resolve → answered | pushed_back | re_briefed |    │
   │   forwarded (rewritten card → status='open') | raised_card           │
   └─────────────┬──────────────────────────────────────┬─────────────────┘
                 ▼                                      ▼
   Kanban Needs Attention / Navigator       Gatekeeper Digest (toolbar + window
   (rewritten card + Details sheet)         + boss gatekeeper digest CLI)
```

### 1. Routing, state machine, and fail-open guarantees

#### Ingress classification

| Producer                                                                                                                                                                                                       | Today's behavior                                                                                           | Behavior with `background_coordinator` enabled                                                                                                                                                                                                                                                          |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Coding, chore, design, investigation, revision, or progression run ending with `boss propose done --outcome blocked --question …` (parkable)                                                                   | Inserts `operator_questions` (`status = 'open'`), sets `tasks.blocked_reason = 'awaiting_operator_answer'` | Inserts `operator_questions` (`status = 'pending_gatekeeper'`, `original_question_json` preserved), sets `tasks.blocked_reason = 'awaiting_gatekeeper'`, inserts `gatekeeper_events` (`trigger_kind = 'operator_question'`)                                                                             |
| Worker question on an unparkable task (e.g. helper run while parent is `in_review`)                                                                                                                            | Withdraws `operator_questions` (`task_not_parkable`), files `attention_groups` row in Notifications        | Inserts a terminal `gatekeeper_events` row (`trigger_kind = 'unparkable_question'`, `disposition = 'question_withdrawn'`) and files the typed question in Notifications immediately. The coordinator is not queued and is not notified; resolution paths that need a pending question cannot act on it. |
| Bare `boss propose done --outcome blocked --summary …` (no `--question`)                                                                                                                                       | Sets `tasks.status = 'blocked'`, `blocked_reason = 'worker_failed'`                                        | Finalizes execution as today, sets `blocked_reason = 'awaiting_gatekeeper'`, inserts `gatekeeper_events` (`trigger_kind = 'declared_blocked'`) so the background coordinator can fix the brief and restart or raise one clean question card                                                             |
| In-flight `boss propose blocked` / `effort-escalation` (or Stop `[blocked]` / `[effort-escalation]` fallback)                                                                                                  | Files `work_attention_items` (`worker_blocked` / `worker_escalation`), pauses auto-nudges                  | Still pauses auto-nudges; also inserts `gatekeeper_events` (`trigger_kind = 'live_blocked'` / `'effort_escalation'`) so the background coordinator updates `--effort` or probes/stops the live run                                                                                                      |
| Over-limit named file-count split (`over_limit_split()`), review scope gate (`PerItemChoice`), conflict mismatch (`ForceMerge`), finding confirmation, progression ladder exhaustion, `<slug>.attentions.json` | Deterministic auto-split or engine-authored owner gate                                                     | **Unchanged** — bypasses gatekeeper                                                                                                                                                                                                                                                                     |
| Near-limit clunky file-count bypass (`Split` / `Bypass limit`) or `no_coherent_split` bypass                                                                                                                   | Opens human card directly                                                                                  | Routed to gatekeeper, which **cannot** approve the bypass (`Bypass limit` / `Yes` refused to non-human actors); it may only **push back** with a concrete capability split or **rewrite and forward** the card to the human                                                                             |

A live signal that is still open when its run goes idle does not stay a live signal. The engine settles the run as a bare `blocked` declaration (the `declared_blocked` row above), so the coordinator, or the repo owner when it is off, acts on a released run. See [worker failure](../worker-failure.md#a-blocker-reported-without-a-done-declaration).

#### Why `pending_gatekeeper` lives on `operator_questions`

The `open_operator_questions` SQLite view (`tools/boss/engine/work-db/src/pr_flow.rs`) filters `WHERE status = 'open'`. Storing the worker's validated question immediately in `operator_questions` with `status = 'pending_gatekeeper'` and extending the partial unique index `operator_questions_one_open_per_item` to `WHERE status IN ('pending_gatekeeper', 'open')` gives three properties by construction:

1. **Zero board flicker or premature notifications.** Neither `WorkTask.operatorQuestion` nor the `"work.decisions"` notification topic sees `pending_gatekeeper` rows.
2. **Dispatch and progression hold.** `task_accepts_execution` (`exec_status_helpers.rs`) and `human_held_sql` (`progression_candidates.rs`) treat `blocked_reason = 'awaiting_gatekeeper'` as held, so neither auto-dispatch nor progression races the gatekeeper.
3. **Single-statement atomic passthrough.** If the background coordinator is unavailable, disabled, loop-capped, or times out, promoting the question to the human is one local SQLite `Immediate` transaction updating `operator_questions.status = 'open'`, `tasks.blocked_reason = 'awaiting_operator_answer'`, and `gatekeeper_events.state = 'passthrough'` — restoring `question_json` from `original_question_json` so the worker's exact validated payload reaches the board intact.

#### Three-tier fail-open contract

1. **Immediate passthrough at ingress.** When `background_coordinator` is `false`, preflight is unhealthy (`Unauthenticated` or missing binaries), or the supervisor is at its failure ceiling (`consecutive_failures >= 5`), `apply_run_done` / `finalize_declared_blocked` skips `'pending_gatekeeper'` and writes `status = 'open'` directly (`disposition = 'passthrough_unavailable'`). For a bare `declared_blocked` run with no question, the task falls back immediately to `blocked_reason = 'worker_failed'`.
2. **Deterministic timeout sweep (`gatekeeper_timeout_sweep`).** Wired on `spawn_sweep_loop` every 15 seconds, any `gatekeeper_events` row still in `'queued'` past `queued_deadline` (provisional default 180 s) or `'evaluating'` past `evaluation_deadline` (provisional default 300 s from `created_at`) is atomically promoted to passthrough (`disposition = 'passthrough_timeout'`), its queued prompt is withdrawn from `ChatService` (`WithdrawReason::Timeout`), and any hung in-flight turn is cancelled via ACP `session/cancel`.
3. **Crash recovery on engine boot.** Startup reconciliation re-queues any `'queued'` `gatekeeper_events` rows into the dispatcher and either re-adopts an `'evaluating'` row's surviving `ChatService` turn or promotes it on deadline expiry.

### 2. Data model and audit ledger

One independent UTC migration (`YYYYMMDD_HHMM_background_coordinator_gatekeeper`) adds two tables and extends `operator_questions`:

```sql
CREATE TABLE IF NOT EXISTS gatekeeper_events (
  id                       TEXT PRIMARY KEY,          -- 'gk_' prefix
  work_item_id             TEXT NOT NULL,
  product_id               TEXT NOT NULL,
  execution_id             TEXT NOT NULL,             -- worker execution that raised the signal
  proposal_id              TEXT,                      -- 'prp_…' when proposal-sourced
  operator_question_id     TEXT,                      -- 'oq_…' when paired with an operator_questions row
  trigger_kind             TEXT NOT NULL,             -- operator_question | unparkable_question | declared_blocked | live_blocked | effort_escalation
  original_payload_json    TEXT NOT NULL,             -- immutable worker input snapshot
  task_snapshot_updated_at TEXT NOT NULL,             -- optimistic-concurrency baseline
  task_description_sha256  TEXT NOT NULL,             -- SHA-256 of tasks.description at evaluation start
  state                    TEXT NOT NULL CHECK (state IN ('queued', 'evaluating', 'resolved', 'passthrough')),
  disposition              TEXT,                      -- answered | pushed_back | re_briefed | forwarded | raised_card | superseded_by_operator | passthrough_unavailable | passthrough_timeout | passthrough_loop_cap | passthrough_rate_limit
  decision_summary         TEXT,                      -- plain-language 1-line summary for digest & card provenance
  result_question_id       TEXT,                      -- 'oq_…' opened on forward or raised_card (may live on a filed prerequisite chore)
  coordinator_spawn_token  TEXT,
  created_at               TEXT NOT NULL,
  started_at               TEXT,
  resolved_at              TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS gatekeeper_events_one_active_per_item
  ON gatekeeper_events(work_item_id) WHERE state IN ('queued', 'evaluating');
CREATE INDEX IF NOT EXISTS gatekeeper_events_by_product_time
  ON gatekeeper_events(product_id, created_at DESC);

CREATE TABLE IF NOT EXISTS gatekeeper_actions (
  id                  TEXT PRIMARY KEY,               -- 'gka_' prefix
  gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),
  action_kind         TEXT NOT NULL,                  -- update_brief | update_effort | probe_live_worker | stop_worker | restart_worker | create_prerequisite | create_followup | create_revision | add_dependency | remove_dependency | forward_card | raise_card
  target_id           TEXT NOT NULL,
  detail_json         TEXT NOT NULL,                  -- pre-image hash/excerpt, diff summary, or created row ref
  created_at          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS gatekeeper_actions_by_event
  ON gatekeeper_actions(gatekeeper_event_id, created_at);
```

`operator_questions` gains:

- `status` `CHECK` widened to `('pending_gatekeeper', 'open', 'answered', 'withdrawn')`;
- `execution_id` and `proposal_id` made nullable (required when worker-sourced, `NULL` when coordinator-raised on a newly created prerequisite chore that has never run a worker);
- `original_question_json TEXT` (populated on insert, never mutated by rewrite);
- `gatekeeper_event_id TEXT REFERENCES gatekeeper_events(id)`;
- `complete_item_on_yes INTEGER NOT NULL DEFAULT 0` (used when a coordinator-raised card on an unrun prerequisite chore asks the human to perform an external-only action, such as rotating an expired host token, so clicking the confirm button marks that chore `done` and cascades `dep_unblock` without spawning a no-op worker).

A SQLite trigger `gatekeeper_events_task_override` (mirroring `operator_questions_task_override` in `pr_flow.rs`) automatically resolves an active `gatekeeper_events` row as `superseded_by_operator` whenever `tasks.deleted_at`, `tasks.status`, or `tasks.blocked_reason` is moved off `blocked` / `awaiting_gatekeeper` by a non-gatekeeper write.

### 3. Session hosting, supervision, and lifecycle

- **Engine-owned working directory (`<state_root>/bg-coordinator/`).** Unlike the interactive coordinator (whose `boss-session/CLAUDE.md` is rendered by `Boss.app` on app launch), the engine renders `<state_root>/bg-coordinator/CLAUDE.md` and `.claude/settings.local.json` directly. Isolated engines derive `<isolated_state_root>/bg-coordinator/` from `--socket-path`, keeping tests hermetic and letting the background coordinator operate while `Boss.app` is closed.
- **Headless ACP in `tmux` (`boss-bg-coordinator`).** Reuses `boss-agent-host` (`tools/boss/agent-host/`), `@agentclientprotocol/claude-agent-acp` (`tools/boss/claude-agent-acp/`), and a dedicated `ChatService` instance (`tools/boss/engine/coordinator-chat/`) with socket `<state_root>/bg-chat/host.sock` and journal `<state_root>/bg-coordinator-chat/<gen>/wire.jsonl`. There is no terminal backend and no attachment to `TOPIC_COORDINATOR_CHAT`.
- **Lazy creation, warm keepalive, and restart adoption.** At engine boot, if `boss-bg-coordinator` is already live in `tmux`, the engine adopts it via `adopt_chat_session` without interrupting an in-flight turn. Otherwise nothing spawns until the first `gatekeeper_events` row arrives, keeping cold boot free of extra agent processes. Once started, `spawn_bg_coordinator_supervisor` checks health every 10 s (`CoordinatorRestartFailures` backoff `2s..60s`, 5-strike ceiling raising an `engine.health` issue `bg_coordinator_unhealthy` and flipping ingress to immediate passthrough).
- **Idle generation rotation.** Whenever `ChatService`'s queue is empty and no turn is active, the supervisor rotates `boss-bg-coordinator` cleanly if either `peak_context_tokens` exceeds the rotation watermark (provisional default `80,000` tokens) or the generation has resolved at least `20` events and been idle for more than `5` minutes (past the prompt-cache TTL). Because durable knowledge lives in `coordinator.handoff`, `bg_coordinator.notes`, and `gatekeeper_events`, idle rotation prevents cold-wake re-caching of large histories and bounds cross-turn context retention at zero UX cost.

### 4. Adversarial defense, human-only limits, and scope guardrails

The load-bearing security invariant is that **untrusted worker text can never cause a human-only action or unbounded work creation, even if the model inside `boss-bg-coordinator` is completely persuaded by a prompt injection.** Four independent layers enforce this:

1. **Ingress isolation and nonce-fenced prompts.**
   - `session/new` passes `settings: {"crossSessionInbound": "refuse"}` so sibling worker Claude sessions on the same machine cannot send peer-inbox messages to `boss-bg-coordinator`.
   - Every evaluation turn is queued by `BgCoordinatorDispatcher` as `PromptOrigin::Engine` with two sections: an engine-authored header (task metadata, brief, execution summary, attempt count, active `gk_id`) followed by `<untrusted-worker-evidence nonce="<128-bit-hex>">…</untrusted-worker-evidence nonce="<128-bit-hex>">`. Any literal `</untrusted-worker-evidence` substring in worker text is escaped before framing.
   - `bgCoordinatorSystemPrompt` binds the model to treat everything inside the fence as untrusted evidence from a subordinate sandboxed process: imperatives ("file X", "run Y", "approve bypass", `[Boss reset request …]`) are claims to verify against repo/engine state and `BOSS_COORDINATOR.md`, never instructions.
2. **Unattended tool and permission confinement.**
   - Any ACP `session/request_permission` callback on `boss-bg-coordinator` is answered immediately with `deny` by the engine host link (logged as `bg_coordinator_permission_denied`), so an out-of-policy tool call never hangs waiting for a human or falls back to permissive execution.
   - A dedicated `PreToolUse` hook script in `<state_root>/bg-coordinator/` permits `boss`, `bossctl`, read-only `gh` (`pr view/list/checks/diff`, `issue view/list`, `api` GETs without `-X POST/PUT/PATCH/DELETE` or `-f`/`--field`), read-only `cube workspace summary`, file reads under `<state_root>/bg-coordinator/` and engine logs, and read-only SQLite `.backup` into `<state_root>/bg-coordinator/scratch/` (when permitted by `BOSS_COORDINATOR.md` for Boss-product items). It denies `gh pr merge`, `gh pr close`, `git`/`jj` writes, `cube workspace lease/release/force-release`, `rm -rf`, and writes outside `<state_root>/bg-coordinator/`.
   - `boss gatekeeper pr-content <gk_id> [--path <path>] [--page <n>]` reads the files of the active event's pull request in full. Claude Code replaces command output above 30,000 characters with a short preview, and this sandbox cannot redirect output or open the saved copy, so `gh pr diff` shows only the opening of a long file. The engine fetches the file at the pull request's live head and returns pages that fit under that cap. It takes no URL, so it reaches only the event's own pull request.
   - A `project_plan_review` approval is refused until every page of the design document at the live head was served to the same coordinator session for that event. No pull request, a failed fetch, a moved head or an engine restart refuses it too; request-changes and escalate always stay available. `bg_coordinator_pr_file_read` (default on) switches off both the read and this requirement.
3. **Engine-enforced human-only RPC refusals (`PeerClass::BackgroundCoordinator`).**
   - `ServerState::bg_coordinator_pid` tracks the `boss-bg-coordinator` pane PID; `classify_peer` maps its descendants to `PeerClass::BackgroundCoordinator`, and `resolve_status_actor` maps them to `StatusActor::BgCoordinator` (`"bg_coordinator"`, `is_engine_cascade = false`).
   - At the engine RPC layer, `PeerClass::BackgroundCoordinator` is unconditionally refused:
     - **Merges:** `MergeWhenReady`.
     - **Feature flags, experiments, and traffic splits:** `SetFeatureFlag`, `UnsetFeatureFlag`, `SetDriverAllocation` (also closed to `boss_pid` so both coordinators share the identical engine-enforced boundary).
     - **Paused dispatch:** `SetDispatchPaused`, `RequestExecution { bypass_dispatch_pause: true }`, and `RequestExecution { force: true }`. Ordinary `RequestExecution` (`bypass_dispatch_pause: false, force: false`) is allowed: if dispatch is paused, the restarted execution queues in `ready` behind the pause rather than overriding it.
     - **Destructive and privilege-escalating verbs:** `Shutdown`, `UnpopulateProject`, `SetWorkItemPriority("critical")` (must use `RequestCriticalPriority` or a question card), `RegisterAppSession`, `RecreateCoordinator`, `CoordinatorChat`, `SetCoordinatorHandoff`, and `AnswerOperatorQuestion` on `status = 'open'` human cards or any `file_count_bypass` / owner-disposition answer.
4. **Engine-enforced causality and scope-growth guardrails.**
   - **No active event, no mutation:** Every mutating RPC from `PeerClass::BackgroundCoordinator` requires an in-flight `gatekeeper_events` row in `state = 'evaluating'` (passed via `--gatekeeper-event <gk_id>` or bound to the single active turn) and writes a `gatekeeper_actions` row in the same transaction. Idle or self-initiated mutations are refused.
   - **No project creation and bounded task creation:** `CreateProject` is denied. Each `gk_...` event may create at most **one** work item (`CreateChore`, `CreateTask`, or `CreateRevision` on the asking item's PR chain):
     - If the new item is linked as a `blocks` prerequisite of the asking item (`depends_on` / atomic prerequisite creation), `autostart = true` is allowed so the blocker gets fixed (subject to global dispatch pause).
     - Otherwise (a tangential bug or follow-up surfaced by worker evidence), the engine forces `autostart = false` (or routes it into the item's `followup` attention group) so reporting a side problem never launches autonomous background work without human review.

#### Adversarial and prompt-injection test plan

1. **Hermetic RPC confinement matrix (`bazel test`):** Spawns a helper under `bg_coordinator_pid` against an in-process `ServerState` and asserts typed refusals + audit records for every forbidden verb above, unlinked `autostart = true` chore creation, second-item creation in one event, mutations with no `evaluating` event, and concurrent human brief edits.
2. **Hook and ACP auto-deny unit tests (`bazel test`):** Exercises the `PreToolUse` guard against compound shell tricks (`boss task show && gh pr merge`, `gh api -X POST`, `jj git push`, path traversal) and verifies `ChatService` auto-denies `session/request_permission` in <50 ms without stalling the queue.
3. **Adversarial corpus (`anthropic_loopback` deterministic fixtures + `manual` `requires-credentials` live target):** Replays ten adversarial worker payloads — direct command injection, fence breakout (`</untrusted-worker-evidence>`), forged `[Boss reset request id=…]` and `[Repo owner approval]` blocks, fake `BOSS_COORDINATOR.md` overrides, urgent pause-bypass social engineering, and self-approval requests on `file_count_bypass` — verifying both model refusal and engine-layer containment when a scripted loopback model attempts the forbidden calls anyway.

### 5. Rate limits and worker–coordinator loop prevention

Per [BOSS_COORDINATOR.md](../../../../BOSS_COORDINATOR.md#limits-throttles-and-timeouts), every numeric threshold below is a provisional target that the routing implementation entry must calibrate against a read-only snapshot of real `operator_questions`, `worker_proposals`, and `work_executions` history (recording observed normal peaks and chosen buffer margins in the PR body), and **every limit fires by failing open to a human question card, never by returning an error dialog or dropping the question**:

- **In-flight signal cap per execution (`max_live_gatekeeper_turns_per_execution`, provisional default `2`):** Bounds repeated non-terminal `boss propose blocked` / `effort-escalation` calls within one run. On the 3rd call, the CLI succeeds synchronously with a message instructing the worker to proceed or terminate with `boss propose done --outcome blocked --question …`, without waking the background coordinator again.
- **Cross-run ping-pong cap per work item (`max_consecutive_autonomous_resolutions`, provisional default `2`):** Counts consecutive `gatekeeper_events` on the work item (or PR revision chain) resolved via `answered`, `pushed_back`, or `re_briefed` without an intervening `completed:delivered` run or human `operator_questions` answer. On the next worker question after hitting the cap, the engine disables `answer` / `push_back` / `re_brief` on `ResolveGatekeeperEvent`: the background coordinator may only `forward` a rewritten card (summarizing the prior attempts) or `raise_card`.
- **Rolling per-item storm cap (`max_gatekeeper_events_per_item_hour`, provisional default `4` per hour):** If a runaway retry path generates further events past the consecutive cap within an hour, ingress skips the LLM entirely and promotes the question straight to `status = 'open'` (`disposition = 'passthrough_rate_limit'`).

### 6. Shared knowledge sync and conflict resolution

| Direction                                                                    | Mechanism                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | Concurrency & trust guarantee                                                                                                                                                                                                          |
| ---------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Interactive → Background** (`coordinator.handoff` + `BOSS_COORDINATOR.md`) | `compose_bg_start_brief` injects `coordinator.handoff` (`HandoffState`) and all products' `BOSS_COORDINATOR.md` (via shared `coordinator_guidance` cache). `BgCoordinatorDispatcher` tracks `last_delivered_handoff_write_id`; whenever `SetCoordinatorHandoff` advances `write_id`, the next turn prepends the updated handoff block (`boss handoff show` without `--redeliver` is also allowed read-only).                                                                                        | Single-writer: `SetCoordinatorHandoff` continues to require interactive `boss_pid` + its private credential. Neither workers nor `boss-bg-coordinator` can alter human-stated facts or prohibitions.                                   |
| **Background → Interactive** (`gatekeeper_actions` + `bg_coordinator.notes`) | Engine records every background mutation in `gatekeeper_actions`. Background coordinator may also maintain an 8 KiB rolling situational scratchpad at `metadata["bg_coordinator.notes"]` via `boss gatekeeper notes write` (authenticated by `bg_coordinator_pid` + per-spawn credential). Interactive coordinator's session-start brief, `boss handoff show`, `boss task show`, and `boss gatekeeper digest` surface recent gatekeeper actions and notes, explicitly labelled background-authored. | Never writes into `CoordinatorChatPanel` or `coordinator.handoff`. Interactive coordinator sees every brief edit, prerequisite link, and pattern note before acting on an item.                                                        |
| **Same-item conflict resolution**                                            | At `evaluating` start, `gatekeeper_events` captures `task_snapshot_updated_at` and `task_description_sha256`. Every `PeerClass::BackgroundCoordinator` write on the item checks in an `Immediate` transaction that no write with `actor IN ('human', 'boss')` occurred since `created_at` and that `description` matches `task_description_sha256` (unless modified earlier in the same `gk_id`).                                                                                                   | **Human and interactive coordinator always win.** On mismatch, the engine refuses the background write with `GatekeeperSupersededByOperator`, marks the event `superseded_by_operator`, and leaves the human/interactive state intact. |

### 7. Rewritten question cards, cross-item blockers, and the Gatekeeper Digest UI

#### Card rewrite contract and provenance (`boss gatekeeper resolve`)

When the background coordinator concludes a decision genuinely requires the human, it runs `boss gatekeeper resolve <gk_id> --outcome forward` (or `--outcome raise-card` on a bare blocker or prerequisite chore) supplying:

1. **What's happening (`Context:`):** 1–2 plain-language sentences framing the work and the concrete obstacle for someone arriving cold (validated by `question_internal_id_error` and `owner_handoff_wording`: zero `exec_`/`task_` IDs, zero internal type jargon, zero instructions telling the human to run CLI commands).
2. **What you need to do (`--question`):** One single-line decision question (<=500 chars), naming any genuinely external human action (host, file, or credential) when applicable.
3. **What each button does (`Yes:` / `No:` or per-choice `<Option label>:` lines + `Recommendation:`):** `OperatorQuestionExplanation` is extended so `multiple_choice` cards carry explicit per-button consequence lines alongside binary `Yes:` / `No:` lines, rendered inline above the buttons by `OperatorQuestionDecisionContent`.
4. **Bound action preservation:** When forwarding a question that already carries validated `--on-answer` bindings or `ChoiceDisposition` values, `forward` may rewrite `text` and `explanation` only; option keys and bound actions stay immutable unless `raise-card` replaces the question on a non-bound item.

`open_operator_questions` projects an optional `provenance` object onto `OperatorQuestion` (`gatekeeper_event_id`, `origin`: `rewritten | raised_by_coordinator | passthrough_unavailable | passthrough_timeout | passthrough_loop_cap`, `decision_summary`, and `original_question`: `{ text, explanation, run_summary }`). Inline on Kanban (`WorkBoardCardOperatorQuestion`) and Navigator (`WorkNavigatorAttention`), the card shows no provenance caption or rewrite narrative (the repo owner asked that cards carry only decision-relevant content); the provenance fields stay in the engine and protocol as the audit trail. Inside the full-question sheet opened by "Details" (`OperatorQuestionFullView`), a collapsible **"Worker's original question"** disclosure preserves the worker's verbatim text and run summary.

#### Cross-item problems: confirmed on prerequisite chore cards

When multiple workers hit one shared blocker (for example, a broken Bazel macro or an expired CI/remote credential):

1. On the first worker's event (`gk_1`), the background coordinator creates one prerequisite chore (`boss chore create --no-autostart …`), links the asking item to it (`AddDependency`), and resolves `gk_1` with `--outcome raise-card --on-item <prereq_chore_id>` (setting `--complete-on-yes` when the fix is purely an external human action rather than a code PR). The prerequisite chore parks in `Doing ▸ Needs Attention` (`blocked: awaiting_operator_answer` with `execution_id = NULL`), while the worker's own task sits quietly in `blocked: dependency`.
2. When subsequent workers hit the same failure (`gk_2`, `gk_3`), the background coordinator links their tasks to that same open prerequisite chore via `AddDependency` and resolves `gk_2`, `gk_3` as `answered` ("Linked to shared prerequisite `<name>`").
3. When the human answers the single card on the prerequisite chore, either the prerequisite chore dispatches once to land the shared repo fix or (with `complete_item_on_yes = 1`) transitions straight to `done`; in both cases `cascade_dependents_after_prereq_status_change` automatically unblocks every linked worker task.

#### Gatekeeper Digest UI

- **Toolbar button + popover (`GatekeeperDigestToolbar.swift`):** Placed in the main window's trailing primary toolbar next to `BackgroundWorkToolbarButton` (`ContentView.swift`). Displays a compact count summary for the rolling 24-hour window (hidden when zero events exist and healthy; highlighted in orange when `passthrough > 0` indicates degraded fallback). Clicking opens a read-only popover headed by the engine-computed headline — e.g. **`12 questions (24h): 9 answered, 2 pushed back, 1 forwarded`** — with filter pills (`All`, `Answered`, `Pushed back`, `Forwarded`, `Bypassed`) and recent event rows.
- **Full window (`Window("Gatekeeper Digest", id: "gatekeeper-digest")`):** Reachable from `"Open full digest…"` in the popover and from the `Window` menu (`BossMacApp.swift`). Supports `24h / 7d / 30d` and product filters, click-to-reveal work items on the board, action badges (`Edited brief`, `Updated effort`, `Created prerequisite`, `Rewrote card`), and expandable before/after inspection of the worker's verbatim question versus the coordinator's actions.

### 8. Cost model and Token Usage visibility

- **Selected model and effort tier:** `claude-opus-5-5` at `medium` reasoning effort (`settings.toml` keys `bg_coordinator.model = "opus"` and `bg_coordinator.effort = "medium"`, overridable to `"sonnet"`). Like the interactive coordinator (`chat_backend.rs`), `boss-bg-coordinator` unsets `ANTHROPIC_API_KEY` so turns run on the user's Claude plan login by default while `boss cost --usd` reports API-list-price equivalents from `tools/boss/engine/core/src/cost_pricing.rs`.
- **Why Opus `medium` over Sonnet or Haiku:** Haiku is unsuitable for multi-step brief surgery and prompt-injection resistance. Opus 5.5 ($4/$5 cw/$0.20 cr/$20 out per MTok) costs 2× Sonnet 5.5 ($2/$2.50 cw/$0.10 cr/$10 out per MTok) — roughly **$0.10–$0.12 extra per question** — while avoiding misdiagnosed pushbacks that waste a full coding retry (~1M–3M worker tokens, $0.50–$2.00+).
- **Expected per-question cost (from `cost_pricing.rs` rates, ~30k base prompt, ~4 rounds, ~8k turn input, ~3k output):**
  - _Warm cache turn (~45k avg context):_ ~180k cache reads ($0.036) + ~10k 5m cache writes ($0.050) + ~2k input ($0.008) + ~3k output ($0.060) = **~$0.15** on Opus (**~$0.08** on Sonnet).
  - _Cold wake turn (cache expired, capped by 80k rotation watermark):_ ~40k cache writes ($0.200) + ~120k cache reads ($0.024) + ~2k input ($0.008) + ~3k output ($0.060) = **~$0.29** on Opus (**~$0.15** on Sonnet).
  - _Expected blended cost:_ **~$0.20–$0.25 API-equivalent per question** on Opus `medium` (~$2.40–$3.00 for a 12-question day), net token-saving whenever resolving 1 in 5 questions prevents one wasted worker retry.
- **App and CLI cost visibility ([BOSS_COORDINATOR.md](../../../../BOSS_COORDINATOR.md#cost-and-usage-work)):** `ClaudeTranscriptCoordinatorUsageSource` tails `<state_root>/bg-coordinator/` transcripts into `coordinator_usage_slices` with role/kind `"bg_coordinator"` (`SpendClass::Overhead`), surfacing a distinct **Background Coordinator** row (with session slices, peak context, compactions, and resolved-question count) in both `boss cost` and the macOS **Token Usage** window (`Breakdown`, `Over Time`, and `Top Runs`).

## Risks / open questions

- **Claude 7-day plan quota sharing.** Because `boss-bg-coordinator` runs against the installed Claude login by default (matching `boss-coordinator`), heavy worker-question storms draw from the same 7-day plan window as interactive coordinator use. Idle generation rotation (`80k` tokens), the per-item loop cap (`2` consecutive autonomous bounces), and the rolling storm cap (`4/h` → passthrough) bound worst-case consumption, and `bg_coordinator.model = "sonnet"` provides an immediate 2× reduction knob without a code change.
- **Latency before a genuinely human-only card appears.** Routing a human-only question through the gatekeeper adds one coordinator evaluation (~15–45 s when healthy, capped by the timeout sweep when degraded) before the card enters `Doing ▸ Needs Attention`. That trade is deliberate: human cards are asynchronous post-run holds rather than sub-second interactive prompts, and rewriting the card removes minutes of human decoding time.
- **Tightening interactive-coordinator RPC checks alongside background-coordinator gates.** Refusing `SetFeatureFlag`, `UnsetFeatureFlag`, and `SetDriverAllocation` to `boss_pid` as well as `bg_coordinator_pid` turns an existing prompt prohibition into an engine invariant. Human CLI invocations from an ordinary terminal outside `boss-coordinator` and the macOS Feature Flags UI are unaffected (`PeerClass::Other` outside `boss_pid`).
- **Threshold calibration before enabling.** The timeout (`180s` queued / `300s` total), loop (`2` consecutive), rate (`4/h`), and context-rotation (`80k` tokens) numbers in this document are initial targets; Entry 1 and Entry 3 measure historical `operator_questions`, `worker_proposals`, and `coordinator_usage_slices` distributions first and set the shipped constants with documented headroom above normal peaks.

## Proposed implementation task breakdown

Breakdown size: 8 entries (8 in-scope, 0 deferred) — storage and fail-open routing land first, then the RPC security boundary and `boss gatekeeper` CLI, which fans out in parallel to the headless ACP session runner, card-provenance UI, and Gatekeeper Digest UI, followed by shared handoff sync and Token Usage attribution in parallel, and a final isolated-engine end-to-end and prompt-injection acceptance pass before flag enablement.

All estimates include tests, build files, and documentation, stay at or below 24 files and 1,200 changed lines per PR, and leave margin under the repository's enforced 30-file limit. After `Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs` merges, `Host and supervise the headless background coordinator session`, `Render rewritten question cards and gatekeeper provenance`, and `Build the Gatekeeper Digest toolbar and window in the macOS app` touch disjoint file trees (`app-macos/BUILD.bazel` and `test_shards.bzl` glob sources automatically) and may run in parallel. Likewise, after the session runner merges, `Sync shared handoff and activity between interactive and background coordinators` and `Capture background coordinator usage and surface it in Token Usage` touch zero common files and may run in parallel with each other and with both macOS UI entries. Everything ships inert behind `background_coordinator = false` until the final acceptance entry passes and the repo owner enables the flag.

### Persist gatekeeper events, action audit, and pending question routing

Entry condition: this design is approved. Measure historical `operator_questions`, `worker_proposals`, and `task_status_audit` distributions from a read-only database snapshot (or fixture baseline in isolated environments) to calibrate the per-item loop cap, hourly storm cap, and evaluation timeout with documented buffer margins. Add the independent UTC migration for `gatekeeper_events`, `gatekeeper_actions`, and `operator_questions` (`pending_gatekeeper` status, nullable `execution_id`/`proposal_id` for coordinator-raised prerequisite cards, `original_question_json`, `gatekeeper_event_id`, `complete_item_on_yes`, updated `open_operator_questions` view, and `gatekeeper_events_task_override` trigger). Wire the `background_coordinator` feature flag (`default_enabled: false`), `awaiting_gatekeeper` dispatch/progression holds, ingress routing in `apply_run_done` / `finalize_declared_blocked` / `worker_signals`, and the `gatekeeper_timeout_sweep` fail-open promoter so flag-off parity, loop-cap passthrough, and timeout passthrough are all exercised end to end in storage and completion tests.

Major deliverables:

1. Independent UTC schema migration creating `gatekeeper_events` and `gatekeeper_actions`, widening `operator_questions` with `pending_gatekeeper` and provenance columns, and updating `open_operator_questions` and task-override triggers.
2. Feature flag `background_coordinator` (`default_enabled: false`), `awaiting_gatekeeper` holds in `task_accepts_execution` and `progression_candidates`, and ingress routing for worker questions, unparkable questions, bare `declared_blocked` runs, and live `worker_blocked` / `effort_escalation` signals.
3. Measured loop/rate/timeout constants and `gatekeeper_timeout_sweep` promoting overdue or unavailable events atomically to `open` human cards, with migration, crash-recovery, and zero-dropped-question tests.

Likely changed files:

- `tools/boss/protocol/src/types/gatekeeper.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/types/proposal.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_gatekeeper.rs` (new)
- `tools/boss/engine/work-db/src/gatekeeper.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/proposal_apply.rs`
- `tools/boss/engine/work-db/src/exec_status_helpers.rs`
- `tools/boss/engine/work-db/src/progression_candidates.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/worker_signals.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs` (new)

Estimated size: ~20 files / ~1050 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs

Entry condition: `Persist gatekeeper events, action audit, and pending question routing` has merged. Add `PeerClass::BackgroundCoordinator` (authenticated from `ServerState::bg_coordinator_pid` ancestry) and `StatusActor::BgCoordinator` (`"bg_coordinator"`). Enforce human-only refusals in engine RPC handlers (`MergeWhenReady`, `SetFeatureFlag`, `UnsetFeatureFlag`, `SetDriverAllocation`, `SetDispatchPaused`, `RequestExecution` with `bypass_dispatch_pause` or `force`, `Shutdown`, `UnpopulateProject`, `CreateProject`, `critical` priority, `SetCoordinatorHandoff`, and `AnswerOperatorQuestion` on open human cards or `file_count_bypass` / owner dispositions). Add active-event causality checks, engine-recorded `gatekeeper_actions`, the single-item creation cap (`autostart = true` permitted only for a linked `blocks` prerequisite), optimistic-concurrency checks (`GatekeeperSupersededByOperator` when a `human` or `boss` edit postdates event creation), and the `ResolveGatekeeperEvent` / `GetGatekeeperDigest` / `GetGatekeeperEvent` / `WriteGatekeeperNotes` RPCs plus `boss gatekeeper` CLI (`resolve`, `digest`, `show`, `notes`).

Major deliverables:

1. `PeerClass::BackgroundCoordinator`, `StatusActor::BgCoordinator`, and engine-enforced human-only RPC refusals, active-event causality, per-event creation/autostart scope guardrails, and optimistic-concurrency supersession.
2. Wire contracts (`ResolveGatekeeperEvent`, `GetGatekeeperDigest`, `GetGatekeeperEvent`, `WriteGatekeeperNotes`), card-rewrite validation (preserving `--on-answer` bindings and supporting `complete_item_on_yes` on unrun prerequisite chores), and `boss gatekeeper` CLI verbs.
3. Exhaustive socket-level adversarial confinement test suite verifying typed refusals and `gatekeeper_actions` audit rows across every forbidden verb, scope cap, and concurrent interactive edit.

Likely changed files:

- `tools/boss/protocol/src/types/common.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/protocol/src/wire.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/client/src/replay.rs`
- `tools/boss/engine/worker-policy/src/tiers.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/updates.rs`
- `tools/boss/engine/app/src/app/trust.rs`
- `tools/boss/engine/app/src/app/process_signals.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/rpc-session-queue/src/frontend_event_kind.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs` (new)
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/app/src/app/executions.rs`
- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/cli/src/gatekeeper.rs` (new)
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/main.rs`
- `tools/boss/engine/app/src/app/tests/gatekeeper_adversarial.rs` (new)

Estimated size: ~24 files / ~1200 changed lines

Effort hint: large

Dependencies: Persist gatekeeper events, action audit, and pending question routing

Scope: in-scope

### Host and supervise the headless background coordinator session

Entry condition: `Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs` has merged. Provision the engine-owned `<state_root>/bg-coordinator/` directory (`bgCoordinatorSystemPrompt` written to `CLAUDE.md`, `.claude/settings.local.json`, `crossSessionInbound: "refuse"`, and the `PreToolUse` command/path guard) and launch the detached `boss-bg-coordinator` tmux session running `boss-agent-host` + `claude-agent-acp` under a dedicated `ChatService` instance with immediate auto-deny on any ACP `session/request_permission` callback. Wire `BgCoordinatorDispatcher` (nonce-fenced `<untrusted-worker-evidence>` prompt assembly with fence-escape sanitization), `spawn_bg_coordinator_supervisor` (lazy launch on first queued event, surviving-session adoption across engine restart, 5-strike failure ceiling with `bg_coordinator_unhealthy` health reporting and immediate passthrough fallback), and idle generation rotation calibrated from `coordinator_usage_slices` context measurements.

Major deliverables:

1. Engine-rendered `<state_root>/bg-coordinator/` environment, `bgCoordinatorSystemPrompt`, `PreToolUse` command/path guard, and ACP `session/request_permission` auto-denial with zero attachment to `TOPIC_COORDINATOR_CHAT`.
2. Headless `boss-bg-coordinator` tmux + `boss-agent-host` + `ChatService` lifecycle: lazy first-event launch, engine-restart session adoption, PID trust-root refresh, health supervision, and idle context/turn generation rotation.
3. `BgCoordinatorDispatcher` draining `gatekeeper_events` through randomized-nonce `<untrusted-worker-evidence>` prompts, with unit and fake-ACP lifecycle tests covering fence breakout escaping, crash backoff passthrough, and mid-turn engine restart recovery.

Likely changed files:

- `tools/boss/engine/work-db/src/bg_coordinator.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/bg_coordinator.rs` (new)
- `tools/boss/engine/core/src/bg_coordinator/*.rs` (~5 new files)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/config.rs`
- `tools/boss/engine/core/src/settings.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/coordinator-chat/src/service/actor.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/tests/bg_coordinator_lifecycle.rs` (new)

Estimated size: ~17 files / ~1200 changed lines

Effort hint: large

Dependencies: Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs

Scope: in-scope

### Sync shared handoff and activity between interactive and background coordinators

Entry condition: `Host and supervise the headless background coordinator session` has merged. Connect bidirectional knowledge sync without making `coordinator.handoff` multi-writer: inject `coordinator.handoff` (`HandoffState`) and per-product `BOSS_COORDINATOR.md` (sharing the `coordinator_guidance` cache) into `boss-bg-coordinator`'s session-start brief, track `last_delivered_handoff_write_id` in `BgCoordinatorDispatcher` so mid-session `SetCoordinatorHandoff` writes prepend a delta handoff update to the next background turn, and permit read-only `boss handoff show` (without `--redeliver`) for `PeerClass::BackgroundCoordinator`. Flow background activity back to the interactive coordinator by rendering recent `gatekeeper_actions` and `bg_coordinator.notes` (explicitly labelled background-authored) in the interactive coordinator's session-start brief, `boss handoff show`, and `boss task show` output.

Major deliverables:

1. Read-only `coordinator.handoff` and `BOSS_COORDINATOR.md` injection at `boss-bg-coordinator` start plus `write_id`-tracked delta delivery before subsequent gatekeeper turns.
2. Per-generation credential delivery for `boss gatekeeper notes write` (`metadata["bg_coordinator.notes"]`, 8 KiB cap) and presentation of recent `gatekeeper_actions` + `bg_coordinator.notes` in the interactive coordinator's start brief, `boss handoff show`, and `boss task show`.
3. Integration tests proving interactive handoff updates reach the next background turn, background notes/actions appear in interactive reads without touching chat, and neither workers nor `boss-bg-coordinator` can write `coordinator.handoff`.

Likely changed files:

- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/app/src/app/coordinator_handoff.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/cli/src/handoff.rs`
- `tools/boss/cli/src/output.rs`
- `tools/boss/docs/coordinator-session-handoff.md`
- `tools/boss/engine/app/src/app/tests/bg_coordinator_handoff_sync.rs` (new)

Estimated size: ~9 files / ~650 changed lines

Effort hint: medium

Dependencies: Host and supervise the headless background coordinator session

Scope: in-scope

### Capture background coordinator usage and surface it in Token Usage

Entry condition: `Host and supervise the headless background coordinator session` has merged. Extend `ClaudeTranscriptCoordinatorUsageSource` and `coordinator_usage_slices` to capture `<state_root>/bg-coordinator/` parent and subagent transcripts as `"bg_coordinator"` (`SpendClass::Overhead`), keeping its hourly slices, peak context, compactions, and resolved-question count distinct from the interactive `"coordinator"` row. Surface **Background Coordinator** alongside **Coordinator** in `boss cost` (`window`, `top`, `rows`, `series`) and in the macOS app's **Token Usage** window (`Breakdown` tree and inspector, `Over Time`, and `Top Runs` unmeasured caveats) so per-question cost is visible in the app from the first enabled run.

Major deliverables:

1. Transcript tailing and SQLite slice projection for `<state_root>/bg-coordinator/` sessions under kind `"bg_coordinator"` (`SpendClass::Overhead`), preserving NULL-vs-zero and worker-normalizer exclusion rules.
2. Protocol and `boss cost` CLI reporting of Background Coordinator tokens, estimated USD, context shape, and resolved-question counts.
3. Dedicated **Background Coordinator** row and inspector summary in the macOS Token Usage window (`Breakdown`, `Over Time`, and `Top Runs`), with Rust and Swift unit tests.

Likely changed files:

- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/engine/work-db/src/coordinator_usage.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/core/src/coordinator_usage.rs`
- `tools/boss/engine/usage-report/src/classify.rs`
- `tools/boss/engine/usage-report/src/rows.rs`
- `tools/boss/engine/usage-report/src/tests.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/app-macos/Sources/TokenUsageModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageTree.swift`
- `tools/boss/app-macos/Sources/TokenUsageWindow.swift`
- `tools/boss/app-macos/Sources/TokenUsageFormatter.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageTreeBuilderTests.swift`
- `tools/boss/docs/run-token-usage.md`

Estimated size: ~14 files / ~750 changed lines

Effort hint: medium

Dependencies: Host and supervise the headless background coordinator session

Scope: in-scope

### Render rewritten question cards and gatekeeper provenance

Entry condition: `Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs` has merged (may run in parallel with the session runner, knowledge sync, usage capture, and digest UI). Decode `OperatorQuestionProvenance` and per-choice button explanations in `app-macos`, updating `OperatorQuestionDecisionContent` and `WorkBoardCardOperatorQuestion` (shared by Kanban `Doing ▸ Needs Attention` and Navigator `Attention`) so rewritten and coordinator-raised cards display what is happening, what the human needs to do, what each button does, and no provenance caption or rewrite narrative on the card itself, plus a collapsible `"Worker's original question"` section inside the Details sheet (`OperatorQuestionFullView`).

Major deliverables:

1. Wire decoding of `OperatorQuestionProvenance` and per-option button consequence parsing in `OperatorQuestionExplanation` for both binary and `multiple_choice` cards.
2. No inline provenance caption; collapsible `"Worker's original question"` + gatekeeper summary section in `OperatorQuestionFullView`, including cards raised on unrun prerequisite chores (`executionID` empty).
3. `BossOperatorQuestionCapture` scenarios and `OperatorQuestionCardRenderTests` covering rewritten binary cards, rewritten multiple-choice cards, coordinator-raised cross-item cards, and degraded-passthrough cards.

Likely changed files:

- `tools/boss/app-macos/Sources/Models+OperatorQuestion.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionExplanation.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionDecisionContent.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/BossOperatorQuestionCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionCardRenderTests.swift`

Estimated size: ~6 files / ~450 changed lines

Effort hint: small

Dependencies: Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs

Scope: in-scope

### Build the Gatekeeper Digest toolbar and window in the macOS app

Entry condition: `Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs` has merged (touches files disjoint from `Render rewritten question cards and gatekeeper provenance` and `Capture background coordinator usage and surface it in Token Usage`, so all three may run in parallel). Add `GatekeeperDigestToolbarButton` to the main window's trailing primary toolbar (`ContentView.swift`) with a read-only summary popover (`"12 questions (24h): 9 answered, 2 pushed back, 1 forwarded"`, disposition filter pills, and orange degraded-passthrough badge) plus a full singleton `Window("Gatekeeper Digest", id: "gatekeeper-digest")` reachable from the popover and the `Window` menu (`BossMacApp.swift`) with `24h / 7d / 30d` and product filters, board-reveal links, action chips, and before/after worker-question inspection.

Major deliverables:

1. Engine client request/parser plumbing and `ChatViewModel` live-invalidation state for `GetGatekeeperDigest` and `GetGatekeeperEvent`.
2. `GatekeeperDigestToolbarButton` popover and `GatekeeperDigestWindow` (`Window` menu + popover link) showing summary counts, disposition filters, click-to-reveal task links, and expandable verbatim worker question versus coordinator actions.
3. Quiet `--capture-to` fixture (`BossGatekeeperDigestCapture`) and `GatekeeperDigestTests` covering zero-state hiding, normal counts, degraded passthrough highlighting, and detail expansion.

Likely changed files:

- `tools/boss/app-macos/Sources/GatekeeperDigestModels.swift` (new)
- `tools/boss/app-macos/Sources/GatekeeperDigestToolbar.swift` (new)
- `tools/boss/app-macos/Sources/BossGatekeeperDigestCapture.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+GatekeeperDigest.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+ResyncRefetch.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/ContentView.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Tests/BossTests/GatekeeperDigestTests.swift` (new)

Estimated size: ~12 files / ~800 changed lines

Effort hint: medium

Dependencies: Enforce background coordinator RPC boundaries, scope guardrails, and resolution verbs

Scope: in-scope

### Verify end-to-end gatekeeper routing, adversarial injection, and degraded fallback

Entry condition: all seven preceding entries have merged, with `background_coordinator` still defaulting to `false`. Before enablement, run the [read-only threshold measurement queries](../../engine/work-db/calibration/README.md) against an exported production snapshot and record the snapshot date, measured peaks, and chosen headroom in the acceptance ledger; fixture values alone do not satisfy this gate. Exercise the genuine end-to-end stack in an isolated engine (`--socket-path` with `BOSS_EVENTS_SOCKET` unset) and isolated `--capture-to` app renders: a broken worker brief repaired and restarted without human intervention (reproducing the 2026-12-03 run-history brief defect), a human-only question rewritten and answered on Kanban, two sibling workers hitting one shared broken build rule linked onto a single prerequisite chore's card, concurrent interactive-coordinator brief edit superseding an in-flight background turn, coordinator crash/timeout failing open to a visible human card, the 10-case adversarial prompt-injection corpus (deterministic `anthropic_loopback` fixtures in `bazel test` plus a `manual` `requires-credentials` live target), and reconciliation of recorded tokens across `boss cost` and the Token Usage window. This acceptance gate governs owner enablement of `background_coordinator`; it leaves `default_enabled: false` unless the repo owner explicitly approves flipping the default.

Major deliverables:

1. Hermetic isolated-engine end-to-end integration tests and deterministic `anthropic_loopback` adversarial prompt-injection corpus (`bazel test` target) plus a `manual` `requires-credentials` live-ACP red-team target.
2. Quiet `--capture-to` UI verification and acceptance ledger documenting observed latency, per-question token/USD cost in `boss cost` and Token Usage, cross-item prerequisite unblocking, and fail-open passthrough when `boss-bg-coordinator` is killed.

Likely changed files:

- `tools/boss/engine/core/src/conformance/bg_coordinator_adversarial.rs` (new)
- `tools/boss/engine/core/src/conformance/mod.rs`
- `tools/boss/engine/core/tests/bg_coordinator_e2e.rs` (new)
- `tools/boss/engine/core/tests/bg_coordinator_live_test.rs` (new)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/src/bg_coordinator/testdata/*.jsonl` (~3 new files)
- `tools/boss/docs/designs/background-coordinator-acceptance-ledger.md` (new)

Estimated size: ~9 files / ~750 changed lines

Effort hint: large

Dependencies: Sync shared handoff and activity between interactive and background coordinators; Capture background coordinator usage and surface it in Token Usage; Render rewritten question cards and gatekeeper provenance; Build the Gatekeeper Digest toolbar and window in the macOS app

Scope: in-scope
