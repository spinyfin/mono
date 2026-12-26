# Rethink the coordinator handoff for several live coordinators

When a Boss user runs the desktop coordinator alongside paired phone sessions, every session rewrites one shared 16 KiB `coordinator.handoff` blob mixing cross-session facts with private scratch notes. This design splits shared user-stated facts into discrete, revision-checked entries delivered invisibly on the next real turn, while keeping working notes private to each session's own replacement. Users get conflict-free continuity across devices and direct UI control over shared facts.

- **Date:** 2026-12-26
- **Status:** Proposed design for review
- **Source baseline:** `spinyfin/mono` `4c995a0d` on `main` (assuming baseline PRs [#5611](https://github.com/spinyfin/mono/pull/5611) and [#5612](https://github.com/spinyfin/mono/pull/5612))
- **Scope:** `tools/boss/engine/{storage-values,feature-flags,work-db,core,app,coordinator-instances,coordinator-chat,coordinator-prompt,client-grpc}`, `tools/boss/{protocol,cli,app-macos}`, and `tools/boss/docs/coordinator-session-handoff.md`
- **Related designs:** [Engine as a Service](engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md), [Retire the coordinator's memory](retire-the-coordinator-s-memory-make-the-defaults-teach-the-right-thing.md), [Background coordinator gatekeeper](background-coordinator-gatekeeper-for-worker-questions.md), [Native SwiftUI coordinator chat panel](native-swiftui-coordinator-chat-panel.md), [Coordinator Threads](coordinator-threads-auto-managed-product-scoped-threads-that-tag-and-filter-the-coordinator-chat.md)
- **Related operational contracts:** [Coordinator session handoff](../coordinator-session-handoff.md), [Per-product coordinator guidance](../coordinator-product-guidance.md), [Connect a phone to the laptop engine over Tailscale](../runbooks/ios-tailscale-setup-and-device-install.md), [Change file-count protocol](../change-file-count-protocol.md)

## Scope vs. the ask

1. **What was asked** — Parent project goal: _"Separate shared facts from each session's own notes, and stop sessions rewriting one shared document."_ Design ask: _"Redesign how several live coordinator sessions (the desktop one, one per paired phone, and later clients) share what they know and hand over when one restarts."_ Specifically, assuming the two in-flight smaller fixes (update notices no longer start a turn and carry only what changed, and instructions limit the handoff to what is not tracked elsewhere), settle: (1) whether shared facts need new storage or fit an existing store such as shared memory files (including comparing against doing nothing further), (2) edit conflicts, contradictory entries, and cross-session removal authority, (3) phone working notes and unfinished work across inactivity stop, replacement, and unpairing, (4) expiry, review, limits, and stopping slow growth back to 16 KB, (5) whether and where the user can see and edit shared facts, (6) background coordinator reads, write credentials, and reset requests, and (7) zero-loss migration from today's document and runtime shutoff, leading with a one-page summary the owner can decide from and keeping the build as few small PRs as possible under roughly 1,500 changed lines each.

2. **What this design solves** — Replaces whole-document handoff rewrites with discrete, revision-checked shared-fact entries delivered passively on each session's next real turn, isolates each session's private working notes so they go only to its own replacement (or once to desktop when a paired device is revoked on the engine), adds a compact Shared Facts viewer and editor to the `Boss.app` Coordinator Chat header, and preserves lossless round-trip switching with today's single document across three focused PRs.

3. **Scope changes** — None. All seven requested design areas and the parent project goal are delivered in full without narrowing, widening, or reframing the ask.

4. **Not delivered** — This design PR delivers only this specification and its validated implementation plan (zero production code edits). Consistent with the ask's constraints (_"Keep it small"_, _"No message sent only to keep sessions in step"_, and _"What the engine already tracks stays out"_), v1 omits a duplicate graphical editor on iOS (phone users steer facts in chat while `Boss.app` provides the visual editor), omits private working notes from the GUI, runs no background model turns to merge facts, and leaves engine-tracked work and durable personal memory in their existing stores.

## One-page summary

**What changes.** Today desktop and every paired phone rewrite one shared 16 KB document whenever a single line changes, mixing cross-session facts with one session's private scratch notes. This design splits those two jobs:

- **Shared facts become separate entries** (world facts, decisions, prohibitions, pending questions, and dated reminders) stored in the engine. Any live interactive session can add, edit, or remove one entry without re-emitting the rest.
- **Working notes belong strictly to one session** and go only to that session's own replacement.
- **Updates never start a turn or post into chat.** Running sessions receive only changed shared facts (and any carry-over update), attached invisibly to their next real user message. The unattended background coordinator reads shared facts the same way on its next event turn and never sees private notes.

**Conflicts, expiry, and staying small.** Adding a fact never conflicts. Editing or removing an entry checks its version; desktop, any paired phone, or you in `Boss.app` may update or remove another session's outdated fact, and contradictory prohibitions fail safe until confirmed. Reminders require an end date and expire automatically; undated entries older than 14 days carry a review badge on session start. Caps are set at **64 active entries and 8 KB of fact text** (768 B/entry, soft warning at 48 entries / 6 KB) plus **4 KB of working notes per session** — more than double today's trimmed ~30-bullet, ~4 KB baseline so migration completes with room to grow while preventing creep back to 16 KB.

**Phone working notes and unfinished work.** Filed tasks, workers, PRs, and chat history live in the engine and keep running across any phone stop. When a phone is **stopped for inactivity**, the engine waits up to 60 minutes for any running background subagent to finish, asks the session to save its private notes, and on wake hands the new session **both** current shared facts and those notes. On **reset or replacement**, only that phone saves its notes (with sanitized interrupted-turn/subagent context on forced resets or crashes). **Revoking** a device on the engine stops its session immediately with zero model calls, keeps shared facts it authored, and hands any non-empty notes **once** to desktop; **unpairing on the phone alone** only forgets phone credentials, so the session sleeps on inactivity and its notes stay under that device until revoked (handing them to desktop) or expire after 30 days of inactivity.

**Seeing and editing facts.** A **`Shared Facts (N)`** button in the **`Boss.app` Coordinator Chat header** on Mac opens a popover to view, add, edit, set expiry on, or delete shared facts (and view any unmigrated pre-upgrade text read-only), alongside `boss handoff show` in a terminal. On iPhone, you inspect or change facts in chat (no second GUI form in v1).

**Upgrade, off switch, and what we give up.** Today's handoff (and any sleeping phone's note) stays intact alongside new entries until split up and retired. Turning the runtime switch off restores both the single-document handoff and previous phone sleep/reset/revoke rules; editing while off and turning it back on supersedes old rows cleanly so lifted prohibitions never return and facts never duplicate. We skip fuzzy duplicate hints on writes, GUI display of private working notes, and an iOS editor form.

**The 3 PRs (~2,960 lines total including tests; PRs 2 and 3 run in parallel after PR 1):**

1. **PR 1 (~1,310 lines) — Shared-fact entries, next-turn passive delivery, safe reset/off-switch round-trip, and CLI.**
2. **PR 2 (~1,090 lines, after PR 1) — Private per-session working notes and reversible phone sleep, reset, and revoke handling.**
3. **PR 3 (~560 lines, after PR 1, parallel with PR 2) — `Shared Facts (N)` viewer and editor in `Boss.app`.**

## Goals

- Separate cross-session user-stated operational facts, decisions, prohibitions, pending questions, and dated reminders from each coordinator session's private working notes so concurrent coordinators (`main`, one per paired phone, and future clients) stop rewriting one shared document.
- Deliver shared-fact additions, updates, removals, expirations, and carry-over changes to running interactive and background coordinators strictly alongside their next real input, with zero standalone sync turns, zero chat-timeline notice bubbles, and zero session polling.
- Preserve a phone coordinator's working notes and surface interrupted local work cleanly across inactivity reaping, explicit or crash replacement, engine revocation, and abandoned local unpairs, with runtime reversibility behind the kill switch.
- Bound handoff size with >2× headroom above today's trimmed ~30-bullet / ~4 KB baseline through mandatory reminder expiry, read-time TTL filtering, 14-day age markers on undated entries, calibrated caps, and start-brief query guidance.
- Give the user direct visibility and one-click add/edit/expiry/remove control over shared facts in `Boss.app` without duplicating editor UI and gRPC CRUD surfaces on iOS in v1.
- Guarantee zero-byte-loss, duplicate-free transitions across initial upgrade (`v1 -> v2`), PR 1 resets before and after carry-over retirement, runtime shutoff (`v2 -> off`), and re-enablement after off-mode edits (`off -> v1 write -> on`).

## Non-goals

- **Background LLM reconciliation or summarization turns.** The engine never runs a model turn to merge contradictory facts, summarize working notes, or parse v1 markdown automatically.
- **Duplicating engine-tracked state or durable personal memory.** Work items, PRs, worker runs, attention cards, `coordinator_threads`, `product_decisions` (`boss decision`), `BOSS_COORDINATOR.md`, and durable personal working-style notes (`MEMORY.md`) remain in their authoritative stores.
- **A native graphical CRUD editor in `BossIOS` in v1.** `Boss.app` provides the visual editor over `engine.sock`; iPhone users steer facts conversationally through their paired coordinator until `Boss.app` migrates Coordinator Chat onto `BossClientKit` in Phase 2 of [Engine as a Service](engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md).
- **Surfacing private per-session working notes in the GUI.** Working notes are ephemeral scratch context for one session's own successor (inspectable via `boss handoff show` on the laptop terminal), not user-curated state in `Boss.app`.

## Current behaviour and why one document fails across live sessions

On `main` today (`4c995a0d`), `CoordinatorRegistry` (`tools/boss/engine/coordinator-instances/src/registry.rs:21-24`) hosts `main` (`boss-coordinator`) alongside lazy per-device ACP instances (`device:<device_id>`, `tools/boss/engine/coordinator-instances/src/instance_id.rs:30-35,84-121`) and read-only `boss-bg-coordinator` (`tools/boss/engine/core/src/bg_coordinator/dispatcher.rs:51-59`). Handoff state lives in one 16 KiB (`MAX_HANDOFF_BYTES`, `tools/boss/engine/core/src/coordinator_handoff.rs:57`) markdown string at `metadata["coordinator.handoff"]` (`tools/boss/engine/work-db/src/coordinator/coordinator_handoff_store.rs:9`), plus `metadata["coordinator.instance.<id>.handoff"]` written only during secondary idle reaping (`coordinator_handoff_store.rs:15,159-176`; `tools/boss/engine/app/src/app/coordinator_handoff.rs:733,765-769`).

Baseline PR [#5611](https://github.com/spinyfin/mono/pull/5611) trims prompt instructions to untracked facts (~4 KiB target, today ~30 bullets), and baseline PR [#5612](https://github.com/spinyfin/mono/pull/5612) replaces active `broadcast_handoff_delta` wakeups (`app/coordinator_handoff.rs:832-955`) with `HandoffDeltaSource` wire-only line diffs prepended to the next real `PromptOrigin::Operator` turn on `ChatService`. Even with both baseline PRs landed, four checkable multi-session defects remain:

1. **Whole-document CAS conflicts and full-blob rewrites on every 1-line edit.** `SetCoordinatorHandoff` checks `expected_write_id` against the entire `coordinator.handoff` string (`coordinator_handoff_store.rs:186-219`). Whenever `main` and `device:<id>` write independent updates before the sibling's next user turn advances its cursor, the second writer fails with `CoordinatorHandoffConflict { current_write_id, current_body }` (`tools/boss/cli/src/handoff.rs:144-152`) and must hand-merge ~30 bullets. Even without a race, adding one line requires the model to re-emit all ~4 KiB verbatim (escaping every `'` as `'"'"'` on Codex inline writes), risking silent line drops (`coordinator_handoff_shrink_warning` at `app/coordinator_handoff.rs:747` warns only past an 80% drop).
2. **Split-brain blindness when an idle-reaped phone wakes up.** When `device:phone` idle-reaps, its body lands in `metadata["coordinator.instance.device:phone.handoff"]`. If `main` updates `metadata["coordinator.handoff"]` while the phone sleeps, `WorkDb::coordinator_successor_handoff("device:phone", Some(replaced_token))` (`coordinator_handoff_store.rs:58-70`) returns **only** the phone's pre-sleep `coordinator.instance.device:phone.handoff` and hides `metadata["coordinator.handoff"]` — pinned by `session_start_brief_prefers_an_instance_idle_reap_handoff` (`tools/boss/engine/core/src/coordinator_tmux/session_start.rs:703-743`). The woken phone starts blind to prohibitions recorded on desktop while it slept.
3. **Secondary lifecycle gaps (subagents, phone resets, and revocation).** `ChatService::activity_snapshot().is_quiescent()` ignores background subagents still running from an earlier turn, letting `SecondaryIdleReaper` (`tools/boss/engine/coordinator-instances/src/secondary_idle.rs:265-456`) kill a screen-locked phone's tmux pane mid-subagent; `recreate_coordinator_instance` skips handoff collection for `device:<id>` (`tools/boss/engine/app/src/app/coordinator_chat.rs:565,634-642`); and `stop_coordinator_instance_locked_inner` deletes `device:<id>` metadata immediately on revocation (`app/coordinator_chat.rs:547-552`).
4. **No per-entry expiry or safe human editing.** Dated reminders and temporary outage notes never expire automatically, and editing one free-text blob from a GUI races whole-blob coordinator writes.

## Alternatives considered

### Alternative 1: Do nothing beyond baseline PRs #5611 and #5612

Keep one `metadata["coordinator.handoff"]` blob (plus `coordinator.instance.<id>.handoff` on idle reap) with passive next-turn line diffs and untracked-only prompt guidance.

- **Why rejected:** Leaves all four defects above intact: concurrent edits to unrelated facts or scratch notes still hit whole-blob CAS conflicts, waking phones still miss global facts written while idle-reaped (`coordinator_handoff_store.rs:58-70`), explicit phone resets drop working notes (`app/coordinator_chat.rs:565`), and reminders never expire.

### Alternative 2: Keep one short shared document, split off per-session working notes, and use next-turn diff delivery

Move per-instance working notes into `coordinator_working_notes[instance_id]` (fixing phone wake/reset note isolation) while keeping shared facts as a single ~4–8 KiB markdown blob rewritten as a whole under `expected_write_id` CAS and delivered via `#5612`'s line diff.

- **Why tempting:** Smaller than discrete shared-fact rows — avoids the `coordinator_shared_facts` table and `boss handoff fact` subcommands.
- **Checkable failures against the project goal (_"stop sessions rewriting one shared document"_):**
  1. **Independent shared facts still collide on whole-blob CAS:** Whenever desktop and a phone each record an unrelated user statement before the other session's next user prompt, the second write still fails CAS and forces an LLM merge of the whole shared document.
  2. **Every 1-line addition or removal still rewrites ~30 bullets (~4 KiB):** Both Claude and Codex must reproduce every untouched prohibition and reminder verbatim on every write (with full single-quote shell escaping on Codex), so one omitted bullet silently erases an active prohibition.
  3. **No automatic expiry on reminders or temporary facts:** Removing an expired reminder still requires an LLM to notice and rewrite the whole blob.
  4. **Whole-document race with human UI edits:** Editing one fact in `Boss.app` while a coordinator turn is in flight conflicts with any concurrent fact write across the entire document rather than isolating version checks per entry.

### Alternative 3: Store shared facts in the shared Claude/Codex memory directory (`~/.claude/projects/<encoded-main>/memory/`)

Write one `.md` file per shared fact inside the directory symlinked across instances by `ensure_shared_memory_link` (`tools/boss/engine/coordinator-instances/src/instance_id.rs:156-226`).

- **Why memory files work for their current precedent, and why that precedent does not apply here:** Under the D4 retention rule from [Retire the coordinator's memory](retire-the-coordinator-s-memory-make-the-defaults-teach-the-right-thing.md) (`tools/boss/engine/coordinator-prompt/src/prompt_template.txt:83-85`), `~/.claude/.../memory/` stores **durable facts about the user's personal working style**. Those change rarely, need no TTL, are never read by `boss-bg-coordinator`, and need no mid-session delta delivery.
- **Checkable failures for operational handoff facts:** (a) Codex coordinators run in a read-only filesystem sandbox (`approval_policy = "on-request"`, [Coordinator session handoff](../coordinator-session-handoff.md) §Codex write form) and cannot write `~/.claude` files unattended without permission-card escalations; (b) running sibling sessions do not re-read `MEMORY.md` mid-session without polling; (c) `boss-bg-coordinator` has no access to `~/.claude/.../memory/` (`tools/boss/engine/core/src/bg_coordinator/prompt.rs:76-86`); and (d) coordinator subagents share the OS user without `--authorization` fencing (`app/coordinator_handoff.rs:676-708`), while editing `MEMORY.md` recreates an un-versioned single shared index file.

### Alternative 4: Fold shared facts into `product_decisions`, `coordinator_threads`, or a single `metadata` JSON array

- **Why rejected:** `product_decisions` (`tools/boss/engine/work-db/src/decisions.rs:63,88-96`) requires a non-null `product_id` and stores permanent architecture/wontfix decisions rather than fleet-wide or expiring operational facts (_"greyarea host is down"_, _"on a flight until 18:00"_); `coordinator_threads` (`core/src/coordinator_handoff.rs:514-580`) already renders `## Active coordinator threads` separately; and one JSON array in `metadata` re-serializes the full collection on every write without SQL indexing on `updated_seq` or `ON DELETE SET NULL` on `product_id`.

### Alternative 5 (Chosen): Discrete `coordinator_shared_facts` + `coordinator_fact_cursors` + uniform `coordinator_working_notes` in `WorkDb`

Store shared facts as individual versioned rows with a persistent monotonic sequence counter, track both fact sequence numbers and carry-over `write_id`s per consumer in `coordinator_fact_cursors`, store per-instance working notes (including one-time revoked-phone handover markers) in `coordinator_working_notes`, and maintain lossless bidirectional `v1` mirroring behind `coordinator_structured_handoff`.

## Chosen approach

```mermaid
flowchart LR
    subgraph Writers["Authorized writers"]
        Main["main coordinator\n(ancestry + --authorization)"]
        Phone["device:<id> coordinator\n(ancestry + --authorization)"]
        App["Boss.app Shared Facts UI\n(registered_app_session)"]
    end

    subgraph Storage["WorkDb"]
        Facts["coordinator_shared_facts\n+ persistent next_seq\n+ coordinator_fact_cursors"]
        Carry["v1_carryover + rollback mirror\n(metadata['coordinator.handoff'])"]
        Notes["coordinator_working_notes\n(keyed by instance_id,\norphaned_for_main_at)"]
    end

    subgraph Consumers["Next-turn & start-brief readers"]
        Live["Live Chat siblings (main / device:<id>)\ninvisible wire preamble on next user turn"]
        Bg["boss-bg-coordinator\nread-only start brief + event delta"]
        Restart["Replacement session\nall active shared facts + own working notes"]
    end

    Main -->|"fact add/update/remove"| Facts
    Phone -->|"fact add/update/remove"| Facts
    App -->|"operator add/update/remove"| Facts
    Main -->|"notes write [--none]"| Notes
    Phone -->|"notes write [--none]"| Notes
    Facts <--> Carry
    Notes <--> Carry
    Facts -->|"updated_seq & carryover_id"| Live
    Facts -->|"read-only"| Bg
    Facts --> Restart
    Notes --> Restart
```

### 1. Storage schema, monotonic sequence invariant, and what stays out

Three small tables across PR 1 (`coordinator_shared_facts`, `coordinator_fact_cursors`) and PR 2 (`coordinator_working_notes`) own all v2 state, with zero fourth orphaned-notes table:

```sql
-- PR 1 migration
CREATE TABLE coordinator_shared_facts (
    id                      TEXT PRIMARY KEY,          -- "fact_<8-alnum>"
    kind                    TEXT NOT NULL,             -- world_fact | decision | prohibition | pending_question | reminder
    product_id              TEXT REFERENCES products(id) ON DELETE SET NULL,
    body                    TEXT NOT NULL,
    revision                INTEGER NOT NULL DEFAULT 1,
    updated_seq             INTEGER NOT NULL,          -- allocated from persistent metadata["coordinator.shared_facts.next_seq"]
    created_at              INTEGER NOT NULL,          -- Unix epoch seconds
    updated_at              INTEGER NOT NULL,
    created_by_instance     TEXT NOT NULL,             -- "main" | "device:<id>" | "operator"
    updated_by_instance     TEXT NOT NULL,
    updated_by_spawn_token  TEXT NOT NULL DEFAULT '',  -- empty for "operator" or "v1_supersede"
    expires_at              INTEGER,                   -- Unix epoch seconds; NOT NULL when kind = 'reminder'
    removed_at              INTEGER,                   -- soft tombstone timestamp
    removed_by_instance     TEXT,
    removal_reason          TEXT,
    CHECK (kind IN ('world_fact', 'decision', 'prohibition', 'pending_question', 'reminder')),
    CHECK (kind <> 'reminder' OR expires_at IS NOT NULL)
);
CREATE UNIQUE INDEX idx_coordinator_shared_facts_seq
    ON coordinator_shared_facts(updated_seq);

CREATE TABLE coordinator_fact_cursors (
    consumer_id                     TEXT PRIMARY KEY,  -- "main", "device:<id>", or "bg_coordinator"
    spawn_token                     TEXT NOT NULL,     -- generation_id for bg_coordinator
    last_seen_seq                   INTEGER NOT NULL,
    last_seen_carryover_write_id    TEXT NOT NULL DEFAULT '',
    last_delivered_at               INTEGER NOT NULL
);

-- PR 2 migration
CREATE TABLE coordinator_working_notes (
    instance_id             TEXT PRIMARY KEY,          -- "main", "device:<id>", or future client instance id
    body                    TEXT NOT NULL,             -- empty iff explicitly_empty = 1
    explicitly_empty        INTEGER NOT NULL DEFAULT 0,
    write_id                TEXT NOT NULL,
    writer_spawn_token      TEXT NOT NULL,
    written_at              INTEGER NOT NULL,
    orphaned_for_main_at    INTEGER,                   -- set on RevokePairedDevice when body/interrupted context is non-empty
    orphaned_device_label   TEXT                       -- paired device display name for one-time delivery to main
);
```

- **Monotonic non-decreasing `updated_seq` invariant:** `updated_seq` is **never** computed as `MAX(updated_seq) + 1` over remaining table rows, because 7-day tombstone/expiry cleanup can delete the row that held the highest `updated_seq`. Instead, every write transaction reads and increments a persistent counter in `metadata["coordinator.shared_facts.next_seq"]` (`seq = MAX(stored_next_seq, COALESCE(MAX(updated_seq) + 1, 1))`, writing `seq + 1` back inside the same `TransactionBehavior::Immediate` transaction). Sequence numbers strictly increase across the lifetime of the database even if the highest row — or every row — is purged.
- **What stays out:** Following [#5611](https://github.com/spinyfin/mono/pull/5611), work items, PRs, worker runs, attention cards, `coordinator_threads`, `product_decisions`, `BOSS_COORDINATOR.md`, and `MEMORY.md` stay out. Start briefs retain `#5611`'s concise query reference (`boss task list --json`, `boss chore list --json`, `boss execution list`, `boss project list --json`, `bossctl agents list`, `boss decision list`, `boss gatekeeper digest`, `gh pr list`).

### 2. Conflicts, contradictions, and cross-session removal

1. **Disjoint additions never conflict.** `boss handoff fact add` inserts a new `fact_<8-alnum>` row (`revision = 1`, fresh `updated_seq`). Concurrent additions from `main`, phones, and `Boss.app` always succeed without retries.
2. **Per-entry `revision` CAS on updates and removals.** `fact update <id>` and `fact remove <id>` check `--expected-revision <n>` (defaulting, when omitted by a coordinator CLI call, to `<id>`'s `revision` as of the caller's `last_seen_seq`, or refusing if `<id>` was created after `last_seen_seq` and not yet read). On mismatch, the engine audits `coordinator_handoff_conflict` and returns only `<id>`'s current `revision`, `kind`, `body`, `expires_at`, `updated_by_instance`, and `updated_at` (≤768 B).
3. **Causal delta cursor without self-echo or skipped sibling writes.** Inside a write transaction producing `new_seq`, the writer's own `coordinator_fact_cursors.last_seen_seq` advances to `new_seq` **only** when `last_seen_seq == new_seq - 1`. On next-turn delta reads for `(consumer_id, spawn_token)`, the engine queries `WHERE updated_seq > :last_seen_seq AND NOT (updated_by_instance = :consumer_id AND updated_by_spawn_token = :spawn_token) ORDER BY updated_seq ASC` and advances `last_seen_seq` on confirmed wire dispatch. Concurrent writers therefore receive each other's intervening facts without seeing echoes of their own writes.
4. **Contradictory entries (no fuzzy word-overlap heuristic).** Because every interactive session already holds the active shared-facts set in context (from its start brief plus next-turn deltas), write-time lexical overlap heuristics are omitted. Every rendered fact carries `[id · rev · kind · writer · updated_at]`. Prompt rules require: when user-stated facts supersede an active entry, update or remove that entry by `id` in the same turn; if two active entries ever contradict, **`prohibition` fails closed** (obey the prohibition until confirmed with the user), while on `world_fact` or `decision` the newer `updated_at` entry governs.
5. **Symmetric removal authority across owner sessions.** Every interactive coordinator (`main` and `device:<id>`) and the local `Boss.app` UI (`operator`) act for the single human owner and may update or soft-remove any shared fact regardless of creator. Removals set `removed_at`, `removed_by_instance`, and optional `removal_reason`, bump `updated_seq` so siblings receive `- REMOVED <id>`, and log `coordinator_fact_removed` with the prior body in `engine-audit.log`. Workers, progression agents, coordinator subagents, and `boss-bg-coordinator` cannot add, edit, or remove facts.

### 3. Working notes and phone session lifecycle (inactivity, replacement, revocation, and local unpairing)

`coordinator_working_notes` (PR 2) keys private scratch context uniformly by `instance_id` (`"main"`, `"device:<id>"`, and future client kinds). `boss handoff notes write` resolves `instance_id` strictly from `ServerState::coordinator_instance_for_pid(peer_pid)`, so one session can never read or overwrite another session's working notes.

- **Engine-tracked work survives untouched:** Tasks, chores, PRs, worker tmux sessions, attention items, `coordinator_threads`, and `coordinator_history_sessions` live in `WorkDb` independently of any phone coordinator pane.
- **Stopped for inactivity (`SecondaryIdleReaper`, `tools/boss/engine/coordinator-instances/src/secondary_idle.rs`):**
  - _Subagent-safe quiescence (gated by `coordinator_structured_handoff`):_ When `coordinator_structured_handoff` is `on`, `SecondaryIdleActivity` treats any `SubagentSnapshot` in `Running` status (`tools/boss/engine/coordinator-chat/src/turns.rs:146-155`, capped at a 60-minute wall-clock age so a wedged subagent entry cannot pin a pane indefinitely) as non-quiescent, preventing screen-locked phones from killing active background research subagents. Turning the flag `off` reverts immediately to root-turn and queue idleness only.
  - _Pre-stop save and wake-up:_ Once idle for `T_idle` with `active_watchers == 0`, `request_idle_handoff` asks `device:<id>` to save its working notes (`boss handoff notes write` or `--none`), then stops tmux while keeping `coordinator_working_notes["device:<id>"]`. When `device:<id>` later wakes (`EnsureInstance` / `SendMessage`), `prepare_session_start_brief_for_instance` renders **both** all current active `coordinator_shared_facts` (fixing `coordinator_successor_handoff` in `coordinator_handoff_store.rs:58-70`) **and** `coordinator_working_notes["device:<id>"]` with its elapsed age.
- **Replaced (`RecreateInstance`, crash / `PaneDead`, `SessionMissing`, driver switch, or context-size rotation):**
  - _30 s phone reset handshake (gated by `coordinator_structured_handoff`):_ When `coordinator_structured_handoff` is `on`, non-forced `RecreateInstance` on `device:<id>` runs the 30 s `request_and_wait` handshake (`tools/boss/engine/core/src/coordinator_tmux/reset_handoff.rs:265`) watching `coordinator_working_notes["device:<id>"]`, closing today's no-handoff device recreate gap (`app/coordinator_chat.rs:565`). Forced resets and abrupt crashes preserve saved rolling `coordinator_working_notes["device:<id>"]` (`WORKING NOTES PRESENT` or `WORKING NOTES STALE`) and populate `SwitchRecoveryBrief` (`core/src/coordinator_handoff.rs:82-98`: `interrupted_turn`, `interrupted_agents`, `referenced_work_ids`, and sanitized excerpt). Turning the flag `off` restores immediate no-handoff phone `RecreateInstance`.
- **Revoked on the engine vs. unpaired locally on the phone (`ios-tailscale-setup-and-device-install.md:107-108`):**
  - _Revoked on the engine (`RevokePairedDevice` / `bossctl devices revoke`, `tools/boss/engine/client-grpc/src/session_service.rs:204-234`):_ Shared facts authored by `device:<id>` stay active in `coordinator_shared_facts`, and `stop_revoked_device` kills `boss-coordinator-dev_<slug>` immediately with **zero model calls**. When `coordinator_structured_handoff` is `on`, if `coordinator_working_notes["device:<id>"]` has a non-empty body (or `ChatService` had an interrupted turn/subagents at teardown, appended as a one-line summary), the row is marked `orphaned_for_main_at = now` with `orphaned_device_label` instead of being deleted; once prepended **once** to `main`'s next real user turn (or `main`'s next start brief), the row is deleted (empty/`--none` rows delete immediately). When `coordinator_structured_handoff` is `off`, revocation deletes `coordinator_working_notes["device:<id>"]` and instance metadata immediately without marking `orphaned_for_main_at`, and any row already marked `orphaned_for_main_at` before the flag was turned `off` stays inert (never delivered to `main` while `off`; delivered once if turned back `on` before expiry).
  - _Unpaired locally on the iPhone only:_ Forgetting Keychain credentials in `BossIOS` sends nothing to the engine; the phone's session stops on inactivity after `T_idle` and saves its working notes under `coordinator_working_notes["device:<id>"]`. If the owner later runs `bossctl devices revoke <device-id>`, those saved notes are marked `orphaned_for_main_at` and handed once to `main` as above. If the forgotten device ID is never revoked, opportunistic write cleanup purges inactive `device:*` rows older than **30 days** (`written_at < now - 2_592_000` when the `instance_id` has no live `CoordinatorRegistry` slot; `main`'s working notes never expire by age), so stranded local-unpair notes do not linger forever.

### 4. Expiry, age review, and limits calibrated against the ~4 KB / 30-bullet baseline

1. **Worked sizing against the 2026-12-26 trimmed baseline:**
   - After cutting engine-tracked inventory on 2026-12-26, the real shared handoff is **~4,096 bytes across ~30 bullets** (~135 B average body, ~450 B for multi-clause host/prohibition bullets).
   - In start briefs, each rendered entry also carries an ~85-byte metadata prefix (`- [fact_k3m9p2d1 · rev 1 · prohibition · main · 2026-12-26T10:42Z] `), adding `30 × ~85 B ≈ 2,550 B` (~6.6 KiB rendered total for 30 entries).
   - Setting limits at 32 entries / 4 KiB would sit at 94–100% full on day one. To provide **>2× headroom** above that measured normal load (`BOSS_COORDINATOR.md` §Limits, throttles and timeouts) so migrating all ~30 bullets completes cleanly at <50% utilization without triggering any warning:
     - **Per-entry body cap (`MAX_SHARED_FACT_BODY_BYTES`):** **`768` bytes** (~70% margin above ~450 B multi-sentence bullets).
     - **Aggregate active shared-facts cap (`MAX_ACTIVE_SHARED_FACTS` / `MAX_SHARED_FACTS_BODY_BYTES`):** **`64` active entries** and **`8,192` bytes (8 KiB) of entry bodies** (soft compaction warning at 75%: **`48` entries or `6,144` body bytes**). At 30 bullets / ~4,096 B, migration finishes at **47% of entry count and 50% of byte cap**, leaving 34 entries and 4 KiB of growth headroom before the hard cap (and 18 entries / 2 KiB before even the soft warning).
     - **Per-instance working-notes cap (`MAX_WORKING_NOTES_BYTES`):** **`4,096` bytes (4 KiB)** per `instance_id` for v2 `boss handoff notes write`.
   - **When caps fire:** At ≥75%, `fact add` succeeds and appends the 5 oldest undated entries so the coordinator can prune stale items. At 100%, `fact add` **never auto-evicts** existing facts; it returns a structured refusal listing active entries oldest-first so the coordinator removes or updates an obsolete entry (`fact remove` and shrinking/size-neutral `fact update` always succeed at 100%). `Boss.app` displays inline form banners, never modal dialogs (`tools/boss/app-macos/AGENTS.md`).
2. **Automatic read-time expiry (`expires_at`, mandatory on `reminder`):**
   - `fact add` and `fact update` accept `--expires-in <30m|4h|2d|14d>` or `--expires-at <RFC3339|YYYY-MM-DD>` (plus `--no-expiry` on non-reminder updates). `kind = reminder` requires `expires_at`.
   - Active reads filter `removed_at IS NULL AND (expires_at IS NULL OR expires_at > :now)` with zero timers or model turns. Running sessions receive `- EXPIRED <id>` on their next turn for entries where `expires_at > :last_delivered_at AND expires_at <= :now`. Tombstones and expired rows older than 7 days (`604_800` s) are purged opportunistically on writes (safe because `next_seq` is persisted separately).
3. **14-day age marker on undated entries:**
   - Undated active entries (`expires_at IS NULL`) with `updated_at <= now - 14 days` render `[14d+ old — remove or update if obsolete]` in start briefs and `Boss.app` (no separate `fact touch` verb needed).

### 5. User visibility and editing (`Boss.app` in v1)

- **Why `Boss.app` only in v1:** `Boss.app` already speaks `FrontendRequest` over `engine.sock` as the authenticated `registered_app_session`. Adding a **`Shared Facts (N)`** pill and popover/sheet in `CoordinatorChatPanel.swift` takes ~9 files (~560 lines including tests and `component_capture` scenes) with zero `.proto` or `client-grpc` churn. Building a second visual CRUD editor in `BossIOS` would require new `boss.client.v1` gRPC methods, `BossClientKit` reducers, and duplicate SwiftUI forms before `Boss.app` migrates Coordinator Chat onto `BossClientKit` in Phase 2; on iPhone, users already view or edit shared facts conversationally in chat, and on a laptop terminal `boss handoff show` remains available to any non-agent user shell.
- **What `Boss.app` exposes:** Grouped list of active shared facts (`Prohibitions`, `World facts`, `Decisions`, `Pending questions`, `Reminders`) with author, timestamp, expiry badge, and 14-day review badge; **Add**, inline **Edit** (text, kind, expiry), and **Remove** actions stamped `updated_by_instance = "operator"` with per-entry `revision` CAS; plus a collapsed **read-only** disclosure showing any active unretired `v1_carryover` block supplied by PR 1 (omitting private per-session working notes, so PR 3 depends strictly on PR 1 and runs in parallel with PR 2).

### 6. Passive delivery, background coordinator access, write credentials, and resets

1. **Passive next-input delivery of both fact rows and carry-over changes (ships inside PR 1):**
   - Building directly on [#5612](https://github.com/spinyfin/mono/pull/5612)'s `ChatService` `HandoffDeltaSource` wire-dispatch hook (`tools/boss/engine/coordinator-chat/src/service/actor.rs:1635-1646`), when `ChatService` dispatches a real `PromptOrigin::Operator` message (`session/prompt` or `_session/steering`), it computes pending deltas for `(instance_id, spawn_token)` from **two** cursor fields on `coordinator_fact_cursors`:
     1. Fact mutations where `updated_seq > cursor.last_seen_seq` (excluding self-writes, plus entries that crossed `expires_at` since `last_delivered_at`); and
     2. Carry-over changes where `active_carryover_write_id` (`carryover.write_id` when `v1_carryover_state == "active"`, else `""`) differs from `cursor.last_seen_carryover_write_id` — inlining the new carry-over body (or `#5612`'s bounded 2 KiB summary pointing to `boss handoff show` when larger) when a new off-mode carry-over became active, or emitting `- RETIRED legacy carry-over (<old_write_id>)` when another session ran `retire-legacy`.
   - Once PR 2 lands, `main` also checks for any row in `coordinator_working_notes` with `orphaned_for_main_at IS NOT NULL`. Non-empty deltas are prepended to `wire_text` only (never to `intent.jsonl` or `CoordinatorChatItem`s, and stripped by `strip_wire_header` on transcript import), advancing `last_seen_seq` and `last_seen_carryover_write_id` (and deleting delivered `orphaned_for_main_at` rows) on wire echo.
   - Matching `#5612`, legacy `CoordinatorBackend::Terminal` (`main` when `coordinator_native_chat` is off) installs no hooks and receives no unsolicited `ClaudeInbox` wakeups; it reads fresh facts via `boss handoff show`, gets per-entry `revision` CAS protection on writes, and receives the full active set on its next start brief.
2. **Background coordinator (`boss-bg-coordinator`) read-only consumption:**
   - `compose_bg_start_brief` (`tools/boss/engine/core/src/bg_coordinator/prompt.rs:58-96`) renders all active `coordinator_shared_facts` plus any active `v1_carryover` on generation turn 1 (recording both `last_seen_seq` and `last_seen_carryover_write_id` for `consumer_id = "bg_coordinator"`), and `compose_handoff_delta` prepends changed/removed/expired fact entries **and** any changed/retired `v1_carryover` (`active_carryover_write_id != last_seen_carryover_write_id`) before `<untrusted-worker-evidence>` on subsequent gatekeeper turns (`dispatcher.rs:95-170`). `boss-bg-coordinator` never receives `coordinator_working_notes` and remains hard-denied on all write, retire, redeliver, and verify calls.
3. **Write credentials and minimal plain-word CLI (4 write subcommands in PR 1, 1 in PR 2):**
   - Interactive CLI mutations require coordinator PID ancestry (`coordinator_peer` + `coordinator_instance_for_pid`) plus constant-time `--authorization` verification (`app/coordinator_handoff.rs:676-708`), using plain-word flags so Codex runs them unattended outside its read-only sandbox (with `--text` redacted on rejected audit logs):
     - `boss handoff fact add --authorization <cred> --kind <kind> [--product <slug>] [--expires-in <dur>|--expires-at <ts>] (--text '<fact>' | -)`
     - `boss handoff fact update <id> --authorization <cred> [--expected-revision <n>] [--expires-in <dur>|--expires-at <ts>|--no-expiry] (--text '<fact>' | -)`
     - `boss handoff fact remove <id> --authorization <cred> [--expected-revision <n>] [--reason '<why>']`
     - `boss handoff retire-legacy --authorization <cred> [--confirm-empty]`
     - `boss handoff notes write --authorization <cred> (--text '<notes>' | - | --none)` _(added in PR 2)_
     - `boss handoff show [--json] [--redeliver]` _(existing read command, extended to print active shared facts, caller working notes, and any unretired `v1_carryover`)_
4. **Reset requests (PR 1 and PR 2):**
   - `[Boss reset request id=<id>]` targets **only** the resetting instance (`main` or `device:<id>`).
   - **In PR 1 (before PR 2 lands):** After `boss handoff verify <id>`, the reset prompt asks the outgoing session to flush any unrecorded shared facts from its final turn via `boss handoff fact add|update|remove` and then save **only its own session reset notes** via `boss handoff write --authorization <cred> ...` (stored strictly in per-instance metadata — see §7 item 4 — never touching `v1_carryover`).
   - **In PR 2:** The reset prompt switches the second step to `boss handoff notes write --authorization <cred> (--text '...' | - | --none)`, waking `request_and_wait` via a fresh `write_id` on `coordinator_working_notes[instance_id]` (`WORKING NOTES PRESENT`, `WORKING NOTES: NONE`, or `WORKING NOTES STALE / MISSING`).

### 7. Zero-loss migration, PR 1 reset isolation, `on <-> off` reconciliation, and kill-switch scope

The default-on `coordinator_structured_handoff` flag (`bossctl flags`) governs all new storage, delivery, and phone-lifecycle rules, closing every migration and toggle hazard deterministically:

1. **Separate `v1_carryover` key and immediate archive so v2 writes never overwrite unretired v1 text:**
   - On first v2 bootstrap from an existing `metadata["coordinator.handoff"]`, `WorkDb` copies that JSON untouched into **both** `metadata["coordinator.handoff.v1_carryover"]` (`v1_carryover_state = "active"`) **and** `metadata["coordinator.handoff.v1_archive"]` immediately (not waiting for `retire-legacy`).
   - Adding v2 facts updates `metadata["coordinator.handoff"]` (the rollback mirror) while leaving `v1_carryover` untouched. Start briefs, `boss handoff show`, and `Boss.app` render `v1_carryover` verbatim alongside v2 facts until `boss handoff retire-legacy` archives the retired copy to `v1_archive` and sets `v1_carryover_state = "retired"` (requiring at least one active v2 fact unless `--confirm-empty` is passed).
   - **Full rollback mirror without 16 KiB read truncation:** Every v2 write composes `metadata["coordinator.handoff"]` from (i) active `coordinator_shared_facts`, (ii) `main`'s private notes (`coordinator.working_notes.main` in PR 1; `coordinator_working_notes["main"]` in PR 2), **and** (iii) when `v1_carryover_state == "active"`, the entire `v1_carryover.body` verbatim, stamping `metadata["coordinator.handoff.last_v2_mirror_write_id"]`. `WorkDb::coordinator_handoff_state()` reads the full stored JSON with no 16 KiB read cap (`16 KiB` in `validate_handoff_body` gates new v1 writes only), so even a full 16 KiB unretired v1 document plus new v2 facts rolls back with **zero bytes lost**.
2. **`off -> write -> on` reconciliation (no resurrected prohibitions, no duplicate facts):**
   - While `coordinator_structured_handoff` is `off`, sessions edit `metadata["coordinator.handoff"]` directly (which started from the last v2 rollback mirror containing all previously active facts).
   - When `coordinator_structured_handoff` is turned back `on` and `WorkDb` detects `metadata["coordinator.handoff"].write_id != last_v2_mirror_write_id` (with `last_v2_mirror_write_id` previously set):
     1. Inside one `Immediate` transaction, `WorkDb` **soft-removes every currently active `coordinator_shared_facts` row** (`removed_at = now`, `removed_by_instance = "v1_supersede"`, `removal_reason = "superseded by v1 write while coordinator_structured_handoff was off"`, allocating a fresh `updated_seq` per row so they remain recoverable for 7 days and audited as `coordinator_facts_superseded_by_v1_write`); and
     2. Promotes the edited `metadata["coordinator.handoff"]` record into `metadata["coordinator.handoff.v1_carryover"]` (`v1_carryover_state = "active"`) and updates `last_v2_mirror_write_id`.
   - Because all pre-toggle rows are now soft-removed, **no prohibition lifted while `off` can return as an active row**, **no unchanged fact appears twice**, the next rollback mirror does not grow across toggles, and running interactive and background sessions receive both the `- REMOVED` tombstones and the new `v1_carryover` (`write_id != last_seen_carryover_write_id`) once on their next turn.
3. **Bidirectional phone working-notes sync (`metadata["coordinator.instance.<id>.handoff"]`):**
   - Each secondary `device:<id>` tracks `metadata["coordinator.instance.<id>.last_v2_mirror_write_id"]`. In PR 2, whenever `metadata["coordinator.instance.<id>.handoff"]` has a different `write_id` (an existing sleeping phone on upgrade, or an idle-reap write made while `coordinator_structured_handoff` was `off`), `WorkDb` imports it losslessly into `coordinator_working_notes["device:<id>"]` (up to 16 KiB). Conversely, every write to `coordinator_working_notes["device:<id>"]` mirrors a `CoordinatorHandoff` record back into `metadata["coordinator.instance.<id>.handoff"]` (or removes it on `--none`).
4. **PR 1 reset isolation and surviving pre-upgrade 16 KiB `boss handoff write` compatibility:**
   - While `coordinator_structured_handoff` is `on` (both in PR 1 alone and after PR 2), legacy whole-document `SetCoordinatorHandoff` (`boss handoff write`, no structured `mutation` field, validated up to **`16 KiB`**, never the 4 KiB v2 working-notes cap) writes **strictly to a per-instance private key** — `metadata["coordinator.working_notes.main"]` for `main` and `metadata["coordinator.instance.<id>.handoff"]` for `device:<id>` in PR 1 (migrated into and mirrored with `coordinator_working_notes[instance_id]` in PR 2).
   - It **never** writes to `v1_carryover` and **never** changes `v1_carryover_state`. Therefore:
     - _Reset before `retire-legacy`:_ A short reset note written via `boss handoff write` lands in that session's private key, wakes `request_and_wait`, leaves the unretired 16 KiB `v1_carryover` completely intact, and hands the replacement session active `coordinator_shared_facts` + untouched `v1_carryover` + its own reset note (and even if a surviving pre-PR-1 session wrote a full 16 KiB handoff on reset, its replacement receives that full body in its private reset-notes section and `metadata["coordinator.handoff"]` mirrors it for rollback).
     - _Reset after `retire-legacy`:_ `v1_carryover_state` stays `"retired"` (never revived), and sibling sessions never see the resetting session's private reset notes.
5. **Complete runtime kill-switch coverage (PR 1 and PR 2):**
   - Setting `bossctl flags set coordinator_structured_handoff off` immediately restores, with no restart: (a) v1 single-document `metadata["coordinator.handoff"]` and `metadata["coordinator.instance.<id>.handoff"]` reads, writes, reset prompts, start briefs, and `BgCoordinatorDispatcher` sync; (b) root-turn-only `SecondaryIdleReaper` quiescence (stopping the 60-minute background-subagent wait on the next sweep); (c) immediate no-handoff `RecreateInstance` on `device:<id>`; and (d) immediate metadata/notes deletion on `RevokePairedDevice` while suppressing delivery of any already-marked `orphaned_for_main_at` rows while `off`.

### 8. Behaviour between PRs, per-part line breakdown, and ordering

- **Standalone behaviour of PR 1 before PR 2 lands:** PR 1 ships `coordinator_shared_facts`, `v1_carryover` (`last_seen_carryover_write_id`), per-instance PR 1 reset storage (`coordinator.working_notes.main` / `coordinator.instance.<id>.handoff`), and passive next-turn `ChatService` (`HandoffDeltaSource`) and `BgCoordinatorDispatcher` delta delivery together with `coordinator_structured_handoff` defaulting `ON`. Live sessions immediately write discrete shared facts and receive new prohibitions/carry-over changes on their next turn, while resets before PR 2 neither erase unretired `v1_carryover` nor revive retired `v1_carryover`.
- **Per-part size breakdown (implementation vs. tests/goldens counted separately):**
  - **PR 1 (~36 files / ~1,310 lines = ~785 impl + ~525 tests/goldens):**
    1. `storage-values` + `feature-flags` (`coordinator_structured_handoff`): ~65 impl + ~20 test = ~85 lines (4 files).
    2. `work-db` migration (`coordinator_shared_facts`, `coordinator_fact_cursors` with `last_seen_carryover_write_id`), `shared_facts.rs` (persistent `next_seq`, `revision` CAS, TTL + 7-day GC, 64-entry/8 KiB caps), and `coordinator_handoff_store.rs` (`v1_carryover`, immediate `v1_archive`, `v1_supersede` `off -> write -> on` reconciliation, per-instance PR 1 reset storage): ~295 impl + ~235 test = ~530 lines (8 files; tests cover 16 KiB + 1 fact + flag off, `off -> remove+edit -> on` with zero resurrected prohibitions/duplicates, PR 1 reset before and after `retire-legacy`, and deleting highest-`updated_seq` row before adding a fact).
    3. `protocol` types/wire (`GetCoordinatorHandoff` / `SetCoordinatorHandoff` optional serde-defaulted fields, saving 8 exhaustive-match files): ~80 impl + ~40 test = ~120 lines (5 files).
    4. `app/{coordinator_handoff,coordinator_chat}.rs`, `coordinator-chat`, and `core/{coordinator_handoff,session_start,reset_handoff,bg_coordinator}` (RPC handler, `HandoffDeltaSource` fact & carry-over deltas, `BgCoordinatorDispatcher` read-only fact & carry-over deltas, start/reset briefs): ~210 impl + ~150 test = ~360 lines (9 files).
    5. `cli/src/handoff.rs` (4 subcommands: `fact add|update|remove`, `retire-legacy`, plus structured `show`), `coordinator-prompt` (`prompt_template.txt`, 4 `testdata/*.txt` goldens, `CoordinatorInstructions.swift`), and `docs/coordinator-session-handoff.md`: ~135 impl/docs + ~80 test/goldens = ~215 lines (9 files).
  - **PR 2 (~27 files / ~1,090 lines = ~625 impl + ~465 tests/goldens; depends on PR 1):**
    1. `work-db` migration (`coordinator_working_notes` with `orphaned_for_main_at`), `working_notes.rs` (including 30-day unrevoked inactive `device:*` cleanup), and bidirectional metadata import/mirror: ~195 impl + ~155 test = ~350 lines (7 files).
    2. `protocol`, `app/coordinator_handoff.rs`, `cli/src/handoff.rs` (`notes write [--none]`), `core/{coordinator_handoff,session_start,reset_handoff}`, and prompt/golden/doc updates: ~220 impl + ~140 test/goldens = ~360 lines (15 files).
    3. Flag-gated `secondary_idle.rs` (60-min running-subagent quiescence guard), `app/{coordinator_chat.rs,server/client_grpc.rs}` (30 s phone `RecreateInstance` wait + `SwitchRecoveryBrief`), and `session_service.rs` (revocation `orphaned_for_main_at` handover + flag-off suppression): ~210 impl + ~170 test = ~380 lines (5 files).
  - **PR 3 (~10 files / ~560 lines = ~335 impl + ~225 tests/capture; depends on PR 1, parallel with PR 2):**
    1. `app/coordinator_handoff.rs` (`registered_app_session` operator auth on shared-fact mutations): ~35 impl + ~45 test = ~80 lines (1 file).
    2. `app-macos` (`BUILD.bazel`, `EngineClient+Parsers.swift`, `ChatViewModel+CoordinatorHandoff.swift`, `CoordinatorChatPanel.swift`, `CoordinatorSharedFactsModel.swift`, `CoordinatorSharedFactsSheet.swift` showing shared facts + read-only `v1_carryover`): ~300 impl (6 files).
    3. `CoordinatorSharedFactsComponentScene.swift` + `CoordinatorSharedFactsModelTests.swift`: ~180 test/capture (2 files).

## Risks / open questions

- **Durable product rules placed in `coordinator_shared_facts` instead of `BOSS_COORDINATOR.md` or `boss decision`:** Mitigated by the 14-day review badge on undated entries, prompt guidance directing product rules to `BOSS_COORDINATOR.md` / `boss decision`, and direct visibility in the `Boss.app` `Shared Facts (N)` popover.
- **Transient >16 KiB rollback payload while a nearly full 16 KiB `v1_carryover` remains unretired:** `WorkDb::coordinator_handoff_state()` and `compose_start_brief` have no 16 KiB read truncation, so rolling back before `retire-legacy` preserves 100% of both the 16 KiB `v1_carryover`, new v2 entries, and `main` notes; once `v1_carryover` is retired, the maximum mirror (`8 KiB` facts + ~1.5 KiB mirror prefixes + `4 KiB` `main` notes ≈ `13.8 KiB`) fits inside v1's 16 KiB write cap as well.
- **Wanting graphical fact editing from `BossIOS` later:** Deferred deliberately out of v1 so `CoordinatorService` gRPC CRUD lands once when `Boss.app` migrates Coordinator Chat onto `BossClientKit`, avoiding duplicate wire and UI implementations today.

## Proposed implementation task breakdown

Breakdown size: 3 entries (3 in-scope, 0 deferred) — The design totals ~2,960 changed lines (~1,745 implementation + ~1,215 tests/goldens) across ~53 unique file touches — exceeding mono's 45-file hard gate (40-file planning target) and the 1,500-line ceiling in 1 or 2 PRs — and decomposes into 3 vertical capability PRs with Entry 2 and Entry 3 running in parallel after Entry 1: (1) discrete coordinator_shared_facts with persistent monotonic next_seq, 64-entry/8 KiB calibrated caps (>2x above today's ~30-bullet/~4 KB baseline), per-instance PR 1 reset isolation, lossless v1_carryover + v1_supersede off/write/on round-trip mirror, 4 CLI write subcommands, and same-PR passive next-turn fact & carry-over deltas to ChatService and BgCoordinatorDispatcher (~36 files / ~1,310 lines: ~785 impl + ~525 test/goldens); (2) per-instance coordinator_working_notes, bidirectional phone notes migration/mirror, 30-day inactive unrevoked device note cleanup, and flag-gated subagent-safe idle reaping, 30 s phone RecreateInstance handoff, and one-time revoked-phone note handover to main (~27 files / ~1,090 lines: ~625 impl + ~465 test/goldens); and (3) the Boss.app Coordinator Chat Shared Facts inspector and editor (~10 files / ~560 lines: ~335 impl + ~225 test/capture). Success is measured against the 2026-12-26 failure: with main and a paired phone live concurrently, both add shared facts and write working notes in the same window with zero CAS conflicts, zero unsolicited model turns or chat notices, each receives only changed facts invisibly on its next real user turn, an idle-reaped phone wakes with both main's new facts and its own notes, revoking a phone on the engine hands non-empty notes once to main with zero model calls, migrating a full 16 KiB or ~4 KB/30-bullet v1 document and toggling the kill switch off->write->on loses zero bytes and resurrects zero lifted prohibitions, and Boss.app edits appear on the next turn.

### Replace shared handoff rewrites with discrete shared facts, passive next-turn deltas, and lossless v1 round-trip

Stop live coordinators from rewriting one shared document ("Separate shared facts from each session's own notes, and stop sessions rewriting one shared document") by storing shared operational facts (`world_fact`, `decision`, `prohibition`, `pending_question`, `reminder`) as discrete rows behind default-on `coordinator_structured_handoff` and delivering both fact deltas and `v1_carryover` changes (`last_seen_carryover_write_id`) passively on the next real turn (`ChatService` wire preamble and `BgCoordinatorDispatcher` event preamble). Route PR 1 resets and pre-upgrade `boss handoff write` calls (up to 16 KiB) to per-instance metadata keys (`coordinator.working_notes.main` and `coordinator.instance.<id>.handoff`) so resets neither overwrite unretired `v1_carryover` nor reactivate retired carry-over. Include regression tests for: (1) full 16 KiB v1 document + `fact add` + flag `off` losing zero bytes, (2) `on -> off` (removing a prohibition and editing a fact) `-> on` soft-removing superseded rows with zero resurrected prohibitions or duplicates, (3) live `ChatService` and `BgCoordinatorDispatcher` receiving changed/retired `v1_carryover` once via `last_seen_carryover_write_id`, (4) PR 1 resets both before and after `retire-legacy`, and (5) deleting the highest-`updated_seq` row via 7-day GC then adding a fact without sequence reuse.

Task kind: project_task

Major deliverables:

1. Add an independent WorkDb migration for coordinator_shared_facts and coordinator_fact_cursors (including last_seen_carryover_write_id) using a persistent non-decreasing sequence counter (metadata["coordinator.shared_facts.next_seq"]), per-entry revision CAS, mandatory expires_at on reminder entries, read-time TTL filtering plus 7-day tombstone/expiry GC, limits calibrated with >2x headroom above the ~4 KB / 30-bullet baseline (768 B/entry, 64 entries / 8 KiB shared-facts bodies with 75% soft warning and oldest-first refusal listing), and the default-on coordinator_structured_handoff kill switch.
2. Implement conflict-free v1/v2 transitions and PR 1 reset isolation: seed metadata["coordinator.handoff.v1_carryover"] and an immediate v1_archive backup from v1 coordinator.handoff, route legacy `boss handoff write` (including PR 1 resets up to 16 KiB) to per-instance metadata keys (`coordinator.working_notes.main` / `coordinator.instance.<id>.handoff`) so resets neither overwrite unretired v1_carryover nor reactivate retired v1_carryover, include unretired v1_carryover and main reset notes in the metadata["coordinator.handoff"] rollback mirror (read without a 16 KiB read cap), and when an off-mode v1 write is detected via last_v2_mirror_write_id, soft-remove prior active fact rows (`removed_by_instance = "v1_supersede"`, recoverable for 7 days) and promote the edited v1 text to v1_carryover without resurrected prohibitions or duplicates.
3. Add plain-word CLI/RPC operations (`boss handoff fact add|update|remove` and `retire-legacy`, plus structured `boss handoff show`) and wire passive next-turn delta delivery for both fact rows (`updated_seq > last_seen_seq`) and carry-over changes (`write_id != last_seen_carryover_write_id`) on ChatService (`HandoffDeltaSource`) and read-only BgCoordinatorDispatcher in this same PR, updating reset prompts, prompt_template.txt, testdata goldens, CoordinatorInstructions.swift, and coordinator-session-handoff.md.

Likely changed files:

- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_structured_handoff.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/migrations/*.rs` (~1 files)
- `tools/boss/engine/work-db/src/coordinator/mod.rs`
- `tools/boss/engine/work-db/src/coordinator/coordinator_handoff_store.rs`
- `tools/boss/engine/work-db/src/coordinator/shared_facts.rs`
- `tools/boss/protocol/src/types/coordinator_handoff.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/requests_tail.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/engine/app/src/app/coordinator_handoff.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/coordinator-chat/src/turns.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/coordinator-chat/src/service/actor.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/engine/core/src/coordinator_tmux/reset_handoff.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/coordinator-prompt/src/prompt_template.txt`
- `tools/boss/engine/coordinator-prompt/src/instructions.rs`
- `tools/boss/engine/coordinator-prompt/testdata/*.txt` (~4 files)
- `tools/boss/app-macos/Sources/Ghostty/CoordinatorInstructions.swift`
- `tools/boss/cli/src/handoff.rs`
- `tools/boss/docs/coordinator-session-handoff.md`

Estimated size: ~36 files / ~1310 changed lines

Reasoning: Delivers discrete shared facts, carry-over-aware passive next-turn delta delivery, and safe PR 1 per-instance reset storage together on day 1 to "stop sessions rewriting one shared document" without intermediate loops or carry-over loss. Estimated ~1,310 lines (~785 impl + ~525 tests/goldens): storage-values + feature flag (~65 impl + ~20 test), WorkDb facts/cursors/monotonic next_seq/v1_carryover+v1_supersede+per-instance reset key (~295 impl + ~235 test), protocol wire/types (~80 impl + ~40 test), app RPC + ChatService/BgCoordinatorDispatcher fact & carry-over deltas + start/reset briefs (~210 impl + ~150 test), and 4 CLI subcommands + prompt/Swift parity/4 goldens/docs (~135 impl/docs + ~80 test/goldens).

Scope: in-scope

Effort: large

Dependencies: none

### Separate per-session working notes and harden phone inactivity, reset, and unpair lifecycle

Isolate each coordinator session's working notes (`main`, `device:<id>`, and future clients) into `coordinator_working_notes` so scratch notes never enter shared facts and go only to that session's own replacement, completing "Separate shared facts from each session's own notes". Fix the `coordinator_successor_handoff` split-brain so an idle-reaped phone waking up sees both all active shared facts and its own pre-sleep working notes, import and mirror per-instance metadata keys in both directions (tested across `v1 -> v2`, `v2 -> off`, and `off -> write -> on`), purge unrevoked inactive `device:*` working notes after 30 days, and gate all three phone lifecycle changes (60-minute subagent idle-reap wait, 30 s phone `RecreateInstance` wait + `SwitchRecoveryBrief`, and `RevokePairedDevice` `orphaned_for_main_at` handover — leaving already-marked rows inert while `off`) behind `coordinator_structured_handoff`.

Task kind: project_task

Major deliverables:

1. Add an independent WorkDb migration for coordinator_working_notes (keyed uniformly by instance_id with 4 KiB v2 cap, explicit --none empty confirmation, orphaned_for_main_at one-time handover columns, 30-day opportunistic cleanup of inactive unrevoked device:<id> rows, lossless import from `coordinator.working_notes.main` and `coordinator.instance.<id>.handoff` including off-mode writes, and reverse mirroring back to those keys).
2. Add `boss handoff notes write (--text ... | - | --none)` scoped by caller PID ancestry and --authorization (keeping 16 KiB pre-upgrade `boss handoff write` bodies accepted without truncation), update reset_handoff to watch coordinator_working_notes[instance_id], and update session-start briefs so every fresh main or device:<id> session receives both current shared facts and its own working notes.
3. Harden secondary device:<id> lifecycle transitions behind `coordinator_structured_handoff` (turning the flag off immediately restores root-turn-only idle quiescence, no-handoff phone RecreateInstance, immediate revocation deletion, and suppresses delivery of any already-marked orphaned_for_main_at row while off): delay SecondaryIdleReaper up to 60 minutes for running background subagents, run the 30 s working-notes wait + SwitchRecoveryBrief fallback on phone RecreateInstance, and on RevokePairedDevice mark non-empty phone working notes orphaned_for_main_at for one-time passive delivery to main with zero model calls.

Likely changed files:

- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/migrations/*.rs` (~1 files)
- `tools/boss/engine/work-db/src/coordinator/mod.rs`
- `tools/boss/engine/work-db/src/coordinator/coordinator_handoff_store.rs`
- `tools/boss/engine/work-db/src/coordinator/working_notes.rs`
- `tools/boss/protocol/src/types/coordinator_handoff.rs`
- `tools/boss/protocol/src/wire/requests_tail.rs`
- `tools/boss/engine/coordinator-instances/src/secondary_idle.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/engine/core/src/coordinator_tmux/reset_handoff.rs`
- `tools/boss/engine/app/src/app/coordinator_handoff.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/server/client_grpc.rs`
- `tools/boss/engine/client-grpc/src/session_service.rs`
- `tools/boss/engine/coordinator-prompt/src/prompt_template.txt`
- `tools/boss/engine/coordinator-prompt/testdata/*.txt` (~4 files)
- `tools/boss/app-macos/Sources/Ghostty/CoordinatorInstructions.swift`
- `tools/boss/cli/src/handoff.rs`
- `tools/boss/docs/coordinator-session-handoff.md`

Estimated size: ~27 files / ~1090 changed lines

Reasoning: Delivers the private-notes and phone-continuity half of "Separate shared facts from each session's own notes" in parallel with Entry 3, with every lifecycle behavior reversible at runtime via coordinator_structured_handoff. Estimated ~1,090 lines (~625 impl + ~465 tests/goldens): WorkDb working_notes migration + 30-day inactive cleanup + bidirectional metadata mirror (~195 impl + ~155 test), CLI/RPC `notes write` + split start brief + reset_handoff + prompt/goldens (~220 impl + ~140 test/goldens), and flag-gated secondary subagent quiescence + 30 s phone RecreateInstance + revocation handover (~210 impl + ~170 test).

Scope: in-scope

Effort: medium

Dependencies: Replace shared handoff rewrites with discrete shared facts, passive next-turn deltas, and lossless v1 round-trip

### Add Shared Facts inspector and editor in Boss.app Coordinator Chat

Let the user inspect, add, edit, set expiry on, and remove shared coordinator facts directly from a `Shared Facts (N)` popover/sheet in `Boss.app`'s Coordinator Chat header (plus a read-only disclosure of unretired `v1_carryover` when present, omitting private working notes), advancing "Separate shared facts from each session's own notes, and stop sessions rewriting one shared document". Stamp GUI edits with `updated_by_instance = "operator"` and per-entry `revision` CAS so an in-flight coordinator turn cannot clobber a human edit and live desktop/phone sessions receive the user's change passively on their next turn. Runs in parallel with Entry 2 against Entry 1's shared-facts and `v1_carryover` RPC contract; keeps v1 small by placing the GUI editor in `Boss.app` only.

Task kind: project_task

Major deliverables:

1. Authorize the registered local Boss.app session (`updated_by_instance = "operator"`) on GetCoordinatorHandoff and structured SetCoordinatorHandoff shared-fact mutations over engine.sock with per-entry revision CAS.
2. Add a `Shared Facts (N)` header control and popover/sheet in Boss.app's Coordinator Chat panel supporting grouped viewing, adding, inline editing, expiry setting, and removal of shared facts, read-only disclosure of unretired v1 carry-over when active, and inline validation banners (no modal dialogs).
3. Add unit tests for operator CAS/limit states and attach light/dark headless screenshots across empty, populated (with expiring and >14-day review-badged entries), inline-edit, and unretired-carryover states via `//tools/boss/app-macos:component_capture`.

Likely changed files:

- `tools/boss/engine/app/src/app/coordinator_handoff.rs`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+CoordinatorHandoff.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatPanel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorSharedFactsModel.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorSharedFactsSheet.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/CoordinatorSharedFactsComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorSharedFactsModelTests.swift`

Estimated size: ~10 files / ~560 changed lines

Reasoning: Gives the user direct inspection and editing of shared facts (plus read-only unretired v1 carry-over supplied by Entry 1, with zero dependency on Entry 2's working notes) in Boss.app in parallel with Entry 2, advancing "Separate shared facts from each session's own notes, and stop sessions rewriting one shared document". Estimated ~560 lines (~335 impl + ~225 tests/capture): registered_app_session operator auth in app/coordinator_handoff.rs (~35 impl + ~45 test), EngineClient + CoordinatorSharedFactsModel + CoordinatorSharedFactsSheet + header button (~300 impl), and component_capture scene + model unit tests (~180 test/capture).

Scope: in-scope

Effort: small

Dependencies: Replace shared handoff rewrites with discrete shared facts, passive next-turn deltas, and lossless v1 round-trip

Non-blocking merge-order hints:

- Separate per-session working notes and harden phone inactivity, reset, and unpair lifecycle / Add Shared Facts inspector and editor in Boss.app Coordinator Chat: Both entries touch tools/boss/engine/app/src/app/coordinator_handoff.rs (working-notes dispatch vs registered_app_session operator authorization on shared-fact mutations); whichever merges second preserves both branches.
