# Coordinator session handoff

When the coordinator session restarts, the incoming session starts with none of what the operator told the outgoing one. This document describes the handoff that closes that gap: what the outgoing session writes, where it lives, how the incoming session is briefed, and what an operator should expect to see.

## The problem it solves

The coordinator is a single long-lived Claude Code session. It is replaced by a fresh one when:

- a Claude Code update ends the `claude` process (or the operator resets the coordinator to pick the update up),
- the app or engine restarts in a way that loses the tmux session,
- the `claude` process crashes or exits,
- the engine's coordinator restart supervisor recreates it after a failure streak.

Unannounced termination gives the outgoing session no chance to run anything. Everything the operator said in it — "I've taken greyarea down", "I re-enabled tmux", "don't file chores about X" — is gone, and the next session acts on stale evidence until the operator notices and repeats themselves. The incident that motivated this: a session filed a chore against a CI host the operator had shut down 40 minutes earlier, then briefed an investigation agent on tmux state the operator had already reversed.

## Design

### What triggers the write: a rolling handoff, refreshed at boundaries

A shutdown-only write cannot protect against unannounced termination. Instead the coordinator keeps a **rolling handoff** and rewrites it at natural boundaries: whenever the operator states a fact that changes the world (a host taken down or brought back, a flag or setting flipped, dispatch paused or resumed), makes a decision, or says not to do something; when an open thread starts or resolves; and before acknowledging a request to restart, update, or reset it. Each write replaces the whole handoff, carrying forward what is still true. The "Session handoff" section of the coordinator prompt (`bossSystemPrompt` in `tools/boss/app-macos/Sources/Ghostty/BossPaneModel.swift`) is what binds the coordinator to this.

### Delivery and the grace period

The engine delivers handoff messages through the `HandoffDelivery` seam (`tools/boss/engine/core/src/coordinator_tmux/inbox.rs`), which has two transport implementations matching the live coordinator's backend:

- **Terminal backend (`ClaudeInbox`).** The request is delivered through Claude Code's local inbox, never the composer, so any unsent text in the coordinator's composer is untouched. The production coordinator is launched with `--settings '{"crossSessionInbound":"accept"}'` so delivery does not depend on user or default inbound policy. Claude Code's inbound values are `accept`, `hold`, and `refuse`; `hold` needs an interactive approval dialog the coordinator cannot answer unattended, and `refuse` drops the request, so `accept` is the only value that confirms delivery.
- **Chat backend (`ChatDelivery`, `tools/boss/engine/core/src/coordinator_tmux/chat_delivery.rs`).** The reset request and authorization delivery/redelivery travel as `PromptOrigin::Engine` prompts through `ChatService`'s single-flight turn queue (`tools/boss/engine/coordinator-chat`). Engine prompts go ahead of queued operator prompts and never pre-empt a turn in flight. Delivery (`deliver` / `deliver_locked`) appends the prompt to `intent.jsonl`, releases the lifecycle lock, and resolves when `boss-agent-host` echoes the `session/prompt` frame in the wire journal. `DELIVERY_TIMEOUT` starts once `ChatService` has accepted the intent (the actor replies before it writes to the host), and every host socket write is bounded (`ServiceTuning::write_timeout`, 5 s), so a stalled host cannot hold the delivery or the lifecycle lock past the deadline. If the deadline expires while the entry is still queued, it is withdrawn (`WithdrawReason::Timeout`, `EngineWithdrawal::Withdrawn`) so it is never delivered late. If it was already dispatched to the host, it cannot be withdrawn: the engine waits a short grace (`DISPATCHED_ECHO_GRACE`) for the wire echo, then fails with a message saying the request may still run and records stage `prompt_dispatched_unconfirmed`; it never claims a dispatched prompt was withdrawn. Turn end comes directly from the ACP JSON-RPC response to that `session/prompt`, not from tailing the transcript. The prompt-changed nudge is also an engine prompt, but it is queued through `deliver_prompt_change_nudge` rather than `deliver` / `deliver_locked` and is excluded from this deadline and withdrawal path (see the adopted-session nudge below).

Both transports keep the same protocol: the same message markers, id verification rules, timeouts (`DELIVERY_TIMEOUT`, `HANDOFF_TIMEOUT`, `LOCK_WAIT_TIMEOUT`, `PENDING_COALESCE_WINDOW`, `AUTHORIZATION_CONFIRMATION_TIMEOUT`), `boss handoff` commands, and delivery-failure error prefix.

**Trust boundary.** `accept` on the terminal backend (and the same inline setting on the chat backend when enabled) means any Claude Code session running as the same user (a Boss worker shares `~/.claude`) can put text in front of the coordinator without approval. The engine therefore never asks the coordinator to trust the sender label or a fixed marker, on either transport. Each reset request carries a random id, `[Boss reset request id=<id>] …`, generated from OS entropy and held by the engine only while that reset is waiting on the coordinator. The coordinator must run `boss handoff verify <id>` (coordinator-only at the worker-tier gate) and acts only if the engine reports that id pending; a forged id, a guessed id, or an id whose reset already finished is refused and the message is ignored. Credential redelivery uses the same rule: `[Boss handoff authorization id=<id>]` is confirmed through `boss handoff verify --authorization <id>` for the current coordinator generation before the credential in that message is used. The coordinator prompt also forbids acting on any other peer message without confirmation in this conversation. Authorization ids are registered only after transport acceptance (inbox write or intent-log append) and expire at the end of the confirmed input turn, when that wait exceeds `PENDING_COALESCE_WINDOW` (120 s), on delivery failure, confirmation timeout, or coordinator replacement; they never verify as reset ids. Verification is idempotent; a reset id stops being pending when the reset ends, whether by handoff, turn end, grace expiry, or delivery failure.

Because pending reset and authorization ids live in engine memory, an engine restart invalidates any id that was still queued when the previous engine died. On the chat backend, `ChatService` installs a `StalePromptFilter` on startup catch-up that withdraws any queued reset or authorization prompt in `intent.jsonl` whose id the new engine no longer holds (`WithdrawReason::StaleOnRestart`) before dispatching, while preserving non-id engine prompts (session-start brief, prompt-changed nudge) and operator prompts.

If delivery misses its deadline on the terminal backend (for example Claude Code holds the message past the deadline), Boss reports failure and withdraws the reset id so a message released late fails verification and is ignored. On the chat backend, a timed-out reset request that is still queued is additionally withdrawn (`WithdrawReason::Timeout`) so it is never sent late at all; one already dispatched to the host is reported as unconfirmed (it may still run) rather than withdrawn. A coordinator that ignores or never receives a request has written no handoff, so a later reset still requests a fresh one.

Terminal coordinator sessions launched without the `--settings` flag above follow the user's inbound policy and may not know the verify step. A reset of such a session can fail delivery or go unobeyed; the app offers "Reset anyway (no fresh handoff)", and the replacement session launches with the current settings and prompt.

Delivery has its own bound (`DELIVERY_TIMEOUT`, 15 s) that does not consume the grace period. On the terminal backend, a `held` receipt is pending, not failure: the wait ends on a correlated transcript record or `delivered` receipt, or fails on an explicit `denied`/`expired`/`refused`/`dropped` receipt or the deadline, and stray or malformed receipt-socket traffic is ignored. On the chat backend, the wait ends on the wire-journal echo of `session/prompt`, or fails immediately if the chat service stops or the ACP session enters `Failed`, or, on the deadline, withdraws a still-queued prompt or reports an already-dispatched one as unconfirmed. If delivery fails on either backend, the session is left running and the error begins `coordinator did not receive the handoff request`; the app keeps the reset UI open and offers "Reset anyway (no fresh handoff)".

The text after that prefix names the step that failed and why, and the app shows it verbatim under the banner (`coordinatorResetDeliveryFailureReason` in `ChatViewModel+BossSession.swift`). The two steps are the credential (`the handoff credential for this session could not be minted (…)`, audit step `credential`) and transport delivery (`inbox delivery failed: …` with audit step `inbox_delivery` on the terminal backend; `chat delivery failed: …` with audit step `chat_delivery` on the chat backend). A deadline expiry during inbox delivery names the furthest stage reached: before the Claude inbox registration could be read, while connecting to the inbox socket, while writing the request, or after the request was written but the coordinator did not accept it as input (it is mid-turn, or its inbound policy is holding cross-session messages). A deadline expiry during chat delivery names the factual queue wait state — that the coordinator is mid-turn, waiting for the agent host's wire echo, host not live, ACP session not ready, chat session failed, or queued behind an earlier engine prompt — and notes when the request was withdrawn from the queue. The audit event `coordinator_handoff_delivery_failed` carries the same `step` and `error`. A generic "could not deliver" with no reason is never shown for an engine-reported failure.

After delivery, the 30 s grace period ends at the first of: a fresh handoff write, the end of the turn the request started (on the terminal backend, an assistant `end_turn` record descending from the injected request UUID; on the chat backend, the ACP response to that `session/prompt`; if no write landed, the missing-handoff warning is shown), or the deadline.

Each persisted handoff has a unique `write_id`, so an earlier write cannot satisfy the wait even when its body and second-resolution timestamp match. A fresh write wakes reset immediately. If grace expires without one, Boss logs an error, displays the missing-context warning, replaces the session, and labels an older saved handoff STALE.

On the terminal backend, the transcript cursor is captured before sending the frame, so completion before delivery confirmation or between reads is retained. On both backends, the lifecycle lock protects validation and queueing/frame send, then is released before awaiting confirmation. Recreation rechecks the spawn token under the lock. Dead or missing sessions skip delivery.

Both lock acquisitions in a reset are bounded by `LOCK_WAIT_TIMEOUT` (10 s): the delivery phase (validate and send the request) and the recreation phase (replace the session). If a competing lifecycle operation, such as supervisor recovery or an app-registration attach, holds the lock longer than that, the reset fails with `coordinator lifecycle busy; try again` and records `coordinator_reset_lock_wait_timeout` with a `phase` of `delivery` or `recreation`, the spawn token and `waited_ms`. This error deliberately does not begin with `coordinator did not receive the handoff request`, so the app does not offer "Reset anyway (no fresh handoff)": a forced reset would only queue behind the same lock. The session stays running and the operator retries. The missing-handoff warning ("Restarting with potentially missing context") is sent only after the recreation lock is held, so a restart that is refused as busy is never announced first.

Resolving which tmux server hosts the coordinator is bounded too. If the durable socket already has the coordinator session, the retired `-L boss` server is not probed at all. Otherwise the legacy probe is limited to `LEGACY_SESSION_PROBE_TIMEOUT` (2 s); a timeout counts as a probe error, the session is assumed absent from the legacy server, and the durable socket is used. A hung retired server therefore cannot stall lifecycle calls made while holding the lifecycle lock.

The handoff is written by the coordinator session itself. The engine never synthesizes one from logs or transcripts.

### Write authorization

Writes require both socket-peer ancestry to the engine-registered coordinator PID and a separate random session credential. The engine creates the credential atomically with the spawn intent, rotates it on replacement, and delivers it in the private initial input, kept outside the session working directory in the engine-owned sibling input home (file mode `0600`). The archived `.claude/handoff-brief.txt` contains no credential. Reset requests include the current credential; after compaction, `boss handoff show --redeliver` from coordinator ancestry requests asynchronous re-delivery to the main session (through Claude Code's inbox on the terminal backend, or as an engine prompt through `ChatService`'s queue on the chat backend), never to the CLI response. On the chat backend, the conversation reducer also redacts the write credential from every text-bearing item and streaming delta before anything crosses the engine-to-app boundary. It is not exported in the environment, included in shared `CLAUDE.md`, or returned by `handoff show`. The CLI supplies it explicitly with `--authorization`; a child or subagent that merely inherits `BOSS_SPAWN_TOKEN` cannot write. Registered workers and progression agents are denied even with the correct credential, independently of the `worker_rpc_tier` flag. Worker command guards deny the entire `boss handoff` family.

The new `coordinator_handoff_rejected` event records the caller PID, bounded parent chain and best-effort argv (the real credential is redacted by substring; a caller-chosen `--authorization` value is redacted only in place). Missing identity or credentials fail closed. A reduction exceeding 80% emits `coordinator_handoff_shrink_warning` with old and new byte counts; a valid write still succeeds.

Enforcement takes effect on engine deployment. A surviving coordinator launched before authorization existed has no credential row, and a session adopted after an engine restart was briefed by an earlier engine. The engine therefore tracks, per spawn token, whether the live session has received its credential (`coordinator.handoff_authorization_delivered_to`, set when a fresh session's brief carries it and when a delivery of it is confirmed on either transport, including the credential inside a confirmed reset request). `boss handoff show` only reads the stored handoff, without minting or delivering a credential. Three paths converge on that marker:

- **Adoption.** When app registration re-associates a surviving session (`attach_coordinator_to_registered_app` → `brief_adopted_coordinator_with_authorization` in `tools/boss/engine/app/src/app/sessions.rs`), a session without the marker is minted a credential under `coordinator_tmux_lock` and sent a `[Boss handoff authorization id=<id>]` message through `HandoffDelivery::deliver_accepted` (inbox on terminal, engine prompt queue on chat), detached from the attach flow. A later re-adoption of the same session does not resend it.
- **`boss handoff show --redeliver`** from coordinator ancestry requests the same delivery on demand and reports the outcome in its response (`authorization_delivery` on `CoordinatorHandoffResult`; the credential itself is never in the response): `requested: true` once the transport accepted the message (inbox frame written on terminal; intent-log entry durable on chat), or `requested: false` with the failing step and reason. The CLI prints this as its last line. Acceptance is reported immediately: a coordinator that runs `show --redeliver` mid-turn only receives the message when that turn ends (inbox input boundary on terminal; next queue dispatch on chat), so the engine confirms in the background under `AUTHORIZATION_CONFIRMATION_TIMEOUT` (15 min) and records the marker on confirmation. On the chat backend, if confirmation times out and the waiter is dropped before dispatch, the queued authorization prompt is withdrawn from the queue (`WithdrawReason::Timeout`) so it cannot be delivered late. Every outcome is audited as `coordinator_handoff_authorization_delivery` with `trigger` (`adoption` or `handoff_show`) and `outcome` (`accepted`, `confirmed`, `failed`, `unconfirmed`). While a delivery awaits confirmation, and after confirmation until that turn ends, a repeat request reports it as pending rather than queueing the credential twice. That coalescing lasts at most `PENDING_COALESCE_WINDOW` (120 s) from the attempt's start, so a confirmed turn that never ends (transcript read error, compaction, or `/clear`) does not block later `--redeliver` for the rest of the session.
- **A reset request** mints the same way, carries the credential, and records the marker once the request is confirmed delivered, so the outgoing session can write a fresh handoff.

Writes still require ancestry. New sessions receive a credential automatically at spawn. This mechanism prevents ambient environment inheritance from granting write access; it is not an OS sandbox against a same-user process deliberately stealing the private brief or a credential explicitly delegated by the coordinator.

#### The 1.0.823 incident

A reset of a coordinator that had outlived the authorization deploy failed with the generic banner. The engine's error was `coordinator did not receive the handoff request: coordinator handoff authorization is unavailable`: the surviving session had no credential row, so the reset failed before any inbox message was sent, and the app dropped the reason. At the time, `boss handoff show` printed the stored handoff while its asynchronous redelivery failed on the same missing row and was only logged, so the session never learned why no credential arrived and could not write at all. The minting above (first landed in 1.0.827), the adoption delivery, the reported redelivery outcome and the step-naming reset error each close one part of that failure.

#### Diagnosis

Before write authorization, the handler stamped every accepted write with the live coordinator record's spawn token. That token is issued in `start_new` (`tools/boss/engine/core/src/coordinator_tmux.rs`: `generate_token` at line 993, `record_coordinator_tmux_spawn_intent` at line 995) and exported into the tmux session environment as `BOSS_SPAWN_TOKEN` (same file, line 1033). It is read from the database, not from the caller, by `current_spawn_token` (`tools/boss/engine/app/src/app/coordinator_handoff.rs` lines 20–25). Nothing compared a caller-presented secret to it. The only gate on the frontend socket was `worker_tier_denial` (`tools/boss/engine/app/src/app/trust.rs` lines 272–280) and the related row-scope check (same file, lines 322–328). Both are inert for ordinary workers while `worker_rpc_tier` is off, and that flag is `default_enabled: false` (`tools/boss/engine/feature-flags/src/lib.rs` lines 405–421).

Writer classes that could therefore land a write, and the check that now closes each one:

- **A cube worker with `worker_rpc_tier` off (the default).** Admitted at `RpcTier::User` and stamped with the live coordinator's spawn token. Closed by the handler's `classify_peer(...).is_agent()` rejection (`coordinator_peer` at `app/coordinator_handoff.rs` lines 27–29, and the Get path at line 44), which runs whether or not the flag is on. When the flag is on, the connection gate also refuses the verb first with `WorkerTierDenied` / `CoordinatorOnly`.
- **A coordinator subagent or child that only inherited `BOSS_SPAWN_TOKEN`.** Ancestry still matches the coordinator pane, so the peer check alone would admit it. Closed by the per-spawn credential minted in `record_coordinator_tmux_spawn_intent` (`tools/boss/engine/work-db/src/coordinator_tmux.rs`; the token comes from the injectable `WorkDb` token generator, which defaults to `generate_token` in `tools/boss/engine/utils/src/token.rs`), never exported to tmux or the environment, and compared in constant time (`handle_set_coordinator_handoff` at `app/coordinator_handoff.rs` lines 136–141). `--authorization` must be supplied explicitly.
- **Any other same-user process, or a test-engine coordinator, hitting the production socket.** Closed by `coordinator_peer`: the socket peer must be a descendant of the engine-refreshed production coordinator pane pid. A foreign engine's coordinator pane is a different pid.

Identical `writer_spawn_token` values in the old audit events therefore do **not** establish that the caller inherited that token or belonged to the coordinator's process tree. Those two events cannot identify which of the classes above authored the October 2026 stub.

### Stored record

One JSON value in the `metadata` table of the engine's own database, under the key `coordinator.handoff`:

```json
{ "body": "...", "written_at": 1756800000, "writer_spawn_token": "…", "write_id": "…" }
```

`written_at` is Unix epoch seconds; `writer_spawn_token` is the spawn token of the coordinator record that was live when the write happened. This is coordinator-private state — it never enters a repo — and it is engine-owned, so it survives app restarts and is reachable only through the engine's RPC surface (`boss handoff …`), never by reading the database.

Alongside it, the coordinator record now stamps `coordinator.tmux_spawned_at` (when the current session started). That is what lets the brief say whether the session that just ended wrote anything after it started.

### How the incoming session consumes it

Every _fresh_ coordinator session receives a **session-start brief** on its first turn. The engine composes the brief in `start_new` (`tools/boss/engine/core/src/coordinator_tmux.rs`, `prepare_session_start_brief`), archives its non-secret content at `.claude/handoff-brief.txt`, and provisions the full input including authorization in the engine-owned sibling input home (`*.coordinator-input`, mode `0600`) outside the coordinator's working directory:

- On the **terminal backend**, the terminal relay (the same mechanism worker panes use for their initial prompt) reads that private input and delivers it on the first turn.
- On the **chat backend**, `complete_chat_launch` queues the private input from `initial-prompt.txt` as the first `PromptOrigin::Engine` `session/prompt` once the ACP session is established.

On both backends, neither the credential nor the handoff appears in launch arguments or environment variables.

If the archive cannot be written, the engine delivers a recovery notice pointing at `boss handoff show` plus the current authorization. An authorization lookup failure is explicitly logged and reported in the delivered notice. The engine refreshes its coordinator PID trust root during supervision even without app registration, and clears stale identity when the PID lookup fails.

The brief also carries, after the handoff, a "Product coordinator guidance" section: every non-archived product's `BOSS_COORDINATOR.md`, read from GitHub at the default branch's HEAD and shown with the commit sha it was read at. That is a separate mechanism with its own states and audit event; see [coordinator-product-guidance.md](coordinator-product-guidance.md).

An _adopted_ session — the engine restarted but the coordinator's tmux session and underlying process survived — keeps its own context and receives no brief. That path is the prompt-change nudge (`maybe_nudge_prompt_change_with_chat` in `coordinator_tmux.rs`), which asks the session to re-read the rendered `CLAUDE.md` when its content changed across the restart, plus the handoff credential delivery described under "Write authorization" when the session has not yet received one. On the terminal backend the nudge uses `tmux send_keys` (auditing `coordinator_prompt_nudge` with `outcome: "sent"` / `"sent_unpersisted"`); on the chat backend it travels through `deliver_prompt_change_nudge` via `queue_engine_prompt_tracked`, returns at durable queue acceptance, is never withdrawn on timeout, audits `outcome: "queued"` / `"queued_unpersisted"`, and advances the stored prompt hash at acceptance. Wire confirmation is audited later from a detached task (stages `intent_queued`, then `prompt_sent` or `prompt_failed`). A later send failure does not re-trigger the nudge on attach. The mechanisms are complementary and share the coordinator lifecycle code; none replaces another.

The brief also carries **why** the previous session ended (tmux session missing, `claude` process exited, operator reset, model change, forced reset without a fresh handoff, or first creation), rendered from `CoordinatorStartReason`.

### The states the brief reports

The brief opens with exactly one of these, and the incoming session is instructed to state which applies in its first reply:

| State                            | Meaning                                                                                                                                                                                                                                                                  | What the session is told to do                                                                      |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------- |
| **HANDOFF PRESENT**              | The session that just ended wrote it (its spawn token matches the writer), written _N_ ago.                                                                                                                                                                              | Summarize it; treat every fact as "as of when it was written"; confirm before acting.               |
| **HANDOFF STALE**                | A handoff exists, but it was written by an _earlier_ session; the one that just ended never wrote one (abrupt kill before its first refresh). Also used when the reset was forced without waiting for a fresh handoff, even if the outgoing session wrote the saved one. | Say so; ask the operator what changed since the handoff's timestamp before relying on any of it.    |
| **NO HANDOFF AVAILABLE**         | No session has ever written one, and a previous session existed.                                                                                                                                                                                                         | Say so explicitly — this is _not_ "nothing to hand off" — and ask the operator what it should know. |
| **NO HANDOFF: none is expected** | First coordinator session on this engine; there is no previous session.                                                                                                                                                                                                  | Nothing; not an alarm.                                                                              |
| **HANDOFF UNREADABLE**           | A value is stored but the engine could not decode it.                                                                                                                                                                                                                    | Treat as missing _and_ tell the operator the stored handoff is corrupt so it can be investigated.   |

"Missing" and "unreadable" are distinct states on purpose (`HandoffState` in `tools/boss/engine/core/src/coordinator_handoff.rs`); the engine never collapses a read failure into an empty success, and `boss handoff show` returns an error, not an empty result, for the unreadable case.

Staleness is always visible: the brief prints the absolute UTC timestamp and the elapsed time for both the handoff and the previous session's start, so "written four minutes ago by the session that just ended" and "written three days ago by some earlier session" read differently.

### What goes in it

Small and high-value. Operator-stated facts that changed the world, each with the time it was stated; decisions; open threads with ids; explicit prohibitions. Not a transcript replay, not status the session can re-read from the engine, not coordinator memory-store content. The engine enforces a 16 KiB cap and rejects blank bodies (`validate_handoff_body`).

### Transcript fallback

Prior sessions' Claude Code transcripts exist on disk under `~/.claude/projects/<encoded session dir>/*.jsonl`. When that directory exists, the brief names it as a **last resort** only: grepping transcripts is slow, unreliable, and only helps when someone already suspects the session is stale. The handoff is the proactive path; the transcript is not a substitute for it.

## CLI

```sh
# Coordinator: rewrite the handoff (stdin, heredoc-friendly).
boss handoff write --authorization '<credential from this session-start brief>' - <<'HANDOFF'
## World state (operator-stated; timestamp each)
- 2026-09-02 19:22 PDT: greyarea CI host is shut down. Do not attribute new failures to it.
## Do not
- Do not file chores about greyarea disk exhaustion.
HANDOFF

# Coordinator: read it back (age, writer, body), without credential delivery.
boss handoff show
boss handoff show --json

# Confirm a reset or credential-delivery id before acting on it.
boss handoff verify <id>

# Explicit recovery from the coordinator's own session: redeliver the write
# credential to the main session (inbox or chat queue) and report acceptance or the failing step.
boss handoff show --redeliver
```

`write`, `show`, and `verify` are coordinator-only. When `worker_rpc_tier` is enabled, a cube worker calling either is refused at the connection gate with a typed `WorkerTierDenied` (`CoordinatorOnly`). With the flag at its default (off), that gate is inert and the worker is admitted at `RpcTier::User`; the handler then rejects the call as an agent (`handoff write rejected` / `coordinator handoff is unavailable to agents`). Other non-agent peers, including a human terminal, may read without coordinator ancestry; writes still require both ancestry and authorization. Omitting `--authorization` reaches the engine and produces a rejection audit event.

### Bidirectional sync with the background coordinator (`boss-bg-coordinator`)

`coordinator.handoff` stays strictly **single-writer** (interactive coordinator only) so untrusted worker prose evaluated by the unattended background coordinator can never weaken or erase operator-stated prohibitions or race whole-document writes:

- **Interactive → Background (`coordinator.handoff` + `BOSS_COORDINATOR.md`).** On the first turn of each `boss-bg-coordinator` generation, `BgCoordinatorDispatcher` (`tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`) composes a session-start brief (`compose_bg_start_brief` in `tools/boss/engine/core/src/bg_coordinator/prompt.rs`) containing the current `HandoffState` (read-only), every non-archived product's `BOSS_COORDINATOR.md` via the shared `coordinator_guidance` cache, and that generation's private write credential for `boss gatekeeper notes write`. `BgCoordinatorDispatcher` tracks `last_delivered_handoff_write_id` (both in memory and on `bg_coordinator.session` metadata for restart adoption): whenever `SetCoordinatorHandoff` advances `write_id`, the next background turn prepends a delta handoff update (`compose_handoff_delta`) before the `<untrusted-worker-evidence>` fence. `PeerClass::BackgroundCoordinator` may also call read-only `boss handoff show` (without `--redeliver`), while `SetCoordinatorHandoff`, `GetCoordinatorHandoff { redeliver: true }`, and `VerifyCoordinatorResetRequest` are refused even if the background process shares an ancestor with `boss_pid` or presents the interactive credential.
- **Background → Interactive (`gatekeeper_actions` + `bg_coordinator.notes`).** Every background mutation is audited by the engine in `gatekeeper_actions`, and `boss-bg-coordinator` may maintain an 8 KiB (`8192`-byte) rolling situational scratchpad at `metadata["bg_coordinator.notes"]` via `boss gatekeeper notes write <scratch-file> --gatekeeper-event <gk_id> --spawn-token <credential>` (authenticated by `bg_coordinator_pid`, active evaluating turn, and the per-generation credential delivered in the start brief and redacted by `ChatService`). Recent `gatekeeper_actions` and `bg_coordinator.notes` are surfaced — explicitly labelled background-authored — in the interactive coordinator's session-start brief, `boss handoff show`, `boss task show` (scoped to events targeting that item plus notes), and `boss gatekeeper digest`, without writing to `coordinator.handoff` or interactive coordinator chat.

## Forensics

The handoff's durable `engine-audit.log` events (see [forensic-surfaces.md](forensic-surfaces.md)) include:

- `coordinator_handoff_written` — every successful write: byte count, writer spawn token, `written_at`.
- `coordinator_handoff_brief` — every fresh coordinator launch: `outcome` (`present` / `missing` / `unreadable`, or `brief_unwritable` when the file could not be written), `start_reason`, the previous session's spawn token and start time, and whether the handoff was written by that previous session.

Together they answer "was a handoff available when session X started, and who wrote it?" without opening the database.

Reset timing is also recorded at each boundary. The app's IPC JSONL records `coordinator_reset_gesture` (Settings or update banner), `coordinator_reset_confirmed`, and `coordinator_reset_rpc_send`. These carry millisecond wall-clock timestamps. Engine audit records `coordinator_reset_rpc_received`, `coordinator_reset_handler_started`, `coordinator_handoff_delivery_started`, `coordinator_handoff_lock_acquired`, `coordinator_reset_lock_acquired` (with `phase` `delivery` or `recreation`), `coordinator_reset_lock_wait_timeout` (same `phase`), `coordinator_handoff_requested` (confirmed delivery), `coordinator_handoff_grace_started`, and `coordinator_handoff_received` or `coordinator_handoff_timeout` (grace end), with millisecond timestamps and elapsed delivery/lock timing. Join the app's RPC send and engine receipt by request ID, then the handoff events by spawn token. Draft text and inbox authentication data are never logged.

To locate where time went in a slow reset, compare the timestamps in order: `coordinator_reset_rpc_send` → `coordinator_reset_rpc_received` → `coordinator_handoff_lock_acquired` / `coordinator_reset_lock_acquired` → `coordinator_handoff_requested` → `coordinator_handoff_grace_started`. A long gap before `rpc_send` is app or dialog time; `rpc_send` to `rpc_received` is the RPC path; `delivery_started` to `lock_acquired` is `coordinator_tmux` lock contention; `lock_acquired` to `requested` is transport delivery (inbox or chat queue); `grace_started` to `received`, `timeout` or `turn_ended_without_write` is time spent waiting on the coordinator itself. Both reset UI entry points share the same RPC path, and the grace timer starts only after delivery is confirmed.

The cause of slow resets seen before these bounds existed is unattributed; a hung retired `-L boss` probe is the leading hypothesis. Attributing one needs a live trace joining `coordinator_reset_rpc_send` with the engine events above.

Inbox delivery records `coordinator_inbox_delivery_stage` for registration read, connection, frame write, lifecycle lock release, and transcript or receipt confirmation. Chat delivery records the equivalent `coordinator_chat_delivery_stage` event for `service_resolved`, `intent_queued`, `lifecycle_lock_released`, and `prompt_sent` (or `prompt_failed` / `prompt_withdrawn` / `prompt_dispatched_unconfirmed`). Each includes an elapsed duration (`elapsed_ms`) and wall-clock timestamp (`ts_epoch_ms`). These measurements distinguish a slow transport from waiting for Claude to accept input, and the furthest stage or queue wait state reached is what a `coordinator_handoff_delivery_failed` deadline error names. Credential deliveries (adoption and `boss handoff show --redeliver`) record `coordinator_handoff_authorization_delivery` with their trigger and outcome.

### Manual verification targets

`coordinator_inbox_live_test`, `coordinator_inbox_real_model_test`, and `coordinator_chat_handoff_live_test` are `manual` targets, excluded from the wildcard suite. `hermetic_test_wrapper.sh` intentionally strips `ANTHROPIC_API_KEY`, so `coordinator_inbox_real_model_test` and `coordinator_chat_handoff_live_test` (which exercises a non-forced reset with a fresh handoff on the real ACP adapter under an isolated engine) are also tagged `requires-credentials` and excluded from worker pre-push affected-test gates, while the credential-free `coordinator_inbox_live_test` remains selectable when affected. It is tagged `no-remote-exec` to run locally with the installed host Claude and tmux binaries, avoiding remote uploads of the host Claude binary.

## What coordinator usage shows about resets and compaction

The coordinator's transcript is also read for usage (see [Coordinator sessions](run-token-usage.md#coordinator-sessions)). Besides tokens, each session-day records the peak context, the compactions and the number of turns an inbound message started, plus the coordinator experiment arms the session launched under. A handoff is read the same way a compaction is: the figures say how often a session grew large enough to need one and how much of its traffic was other sessions rather than the operator. Arms are copied from the spawn record at first capture, so a session that survives a flag change stays labelled with the arm it launched under, and the first session after a reset takes the arms written at that spawn.
