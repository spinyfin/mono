# Worker liveness: what the agent indicator derives from, and how the engine converges

This document states a contract that had never been written down. Three layers each looked locally correct while disagreeing with each other, which is why "several tasks have attached agents but are showing the yellow dot or no agent icon" was so hard to attribute: no layer was obviously wrong.

## The three layers

| Layer                   | Lives in                                                                  | Lifetime                                                                                                                                                                                                                        | What it actually knows                                                                                                    |
| ----------------------- | ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| **Durable state**       | `work_executions.status`, `work_runs.shell_pid`, `work_runs.host_id`      | Survives engine restart, survives the execution going terminal                                                                                                                                                                  | The recorded facts: what status the engine last wrote, and the tmux pane pid (`#{pane_pid}`) recorded at spawn / adoption |
| **Derived bookkeeping** | `LiveWorkerStateRegistry`, `WorkerPool` claims, `WorkerRegistry` slot map | In-memory; empty after any engine restart; cleared unconditionally by `release_worker_pane`. Rebuilt at boot (see below) before anything else gets a turn, from durable state rather than the app — tmux is the sole pane host. | The engine's _belief_ about what is running                                                                               |
| **Presentation**        | `LiveWorkerState` on the wire → `AgentActivityState` in the macOS app     | Per broadcast                                                                                                                                                                                                                   | Whatever the layer above told it                                                                                          |

## The contract

**The agent indicator derives from `LiveWorkerState.activity`**, mapped by `AgentActivityState.init(runtime:liveState:)` in `Models+WorkerActivity.swift`. When no `LiveWorkerState` exists for the row, it falls back to `WorkTaskRuntime.executionStatus` — the DB projection.

Both inputs are engine-owned. **The app has no independent liveness signal and must not acquire one.** Painting from `bossctl agents list`-style polling, from pane existence, or from a `waiting_human` special case would each hide a disagreement rather than end it — the indicator would look right while the engine still could not see, stop, or avoid duplicating the worker.

So: **a wrong indicator is an engine bug, essentially always.** The app is a faithful renderer of what it is told.

## The row must not disagree with the pane

The two inputs above are not peers. `LiveWorkerState.activity` is fed event-by-event from the worker's own hook stream and is the authority on moment-to-moment activity. `work_executions.status` is the durable projection of it, and it is what every other consumer reads — dispatch admission, the liveness sweeps, the reaper, attention surfacing, the kanban's fallback path, and every CLI/JSON reader. The merge-poller's staged-URL recheck also reads `activity` directly to gate revision finalization while a worker is `Working`: it defers a revision's staged PR URL only within `DEFAULT_STAGED_PR_MID_TURN_DEFER_SECS` of when the URL was staged, so a genuinely mid-turn worker still gets to record its own contributed head at its turn boundary; once that horizon expires (or the worker is not observed live), the staged URL finalizes on its own. A projection does not get to contradict what it projects, and liveness alone — outside that bounded window — does not double as a completion signal.

Until mono#2673 it did. `PaneSpawnRunner` stamped `waiting_human` on the row the instant the pane came up and nothing ever cleared it, so a worker mid-`Bash`-call stored `waiting_human` for its entire life:

```text
bossctl agents:  slot 4  activity: working  tool: Bash   last_tool_end: 35s ago
work_executions: exec_…   status: waiting_human          finished_at: null
```

Two live surfaces, flatly contradicting each other, with the wrong one being the one everything downstream reads. Anything hunting stuck workers could not see a working worker; anything hunting workers that need an operator saw every worker in the system.

The two statuses now mean what they say, and both are `is_live()`:

| Status          | Meaning                                                                                                               | Written by                                                                                 |
| --------------- | --------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ |
| `running`       | The agent is working — the engine is inside `run_execution`, or the pane is up and its agent owns the turn loop.      | The dispatch path (`RunWaitState::WorkerPaneAlive`), and `awaiting_input_status` on resume |
| `waiting_human` | The agent is blocked on a person: it emitted its driver's awaiting-input signal and will not progress until answered. | `awaiting_input_status` only                                                               |

`waiting_human` has exactly one writer and exactly one clearer, both in `engine/core/src/awaiting_input_status.rs`, driven off `WorkerActivity::WaitingForInput` transitions from hook dispatch and periodic reconciliation. That signal requires a stored open operator question or a blocking notification from a driver declaring `Capability::AwaitingInputSignal`; an idle prompt, finished turn or elapsed silence alone is insufficient. The write is guarded in SQL to the `running` ⇄ `waiting_human` pair, so a late hook can never drag a settled row (terminal, `waiting_review`, `waiting_merge`) back into a live status.

### A run the engine is still starting has a worker

`LiveWorkerStateRegistry` learns of a worker when its pane's shell exists, and forgets it when the pane is reaped. Neither edge lines up with the row:

- The row turns `running`, with its run committed and its cube lease bound, before the spawn has composed a prompt, provisioned the driver or created a pane. That gap is seconds on a good day.
- A spawn that fails is reaped out of the registry before its row is finished: the row stays `running` while the workspace is preserved and released, which can take minutes.

In both windows the registry says "no worker" about a run the engine itself is in the middle of starting or tearing down. An explicit start (`bossctl work start`, `bossctl agents launch`, a drag to Doing) replaces a `running` row that has no worker, which is how a row whose worker died with the engine gets unstuck, so it must not read these windows as "worker gone". `ExecutionCoordinator::request_execution_via_db` therefore asks two things: does the registry have a live pane for the run, or is the engine still starting it (its dispatch reservation is held, or `run_execution` is still driving its spawn). The request reads both sets once before opening the store transaction, and again non-blockingly inside it (`try_lock`; a busy lock counts as starting), so a dispatch that reserves and commits its run between the two reads is still seen. The reads never block inside the transaction because the reservation table lock is held across DB calls elsewhere. A request that lands in either window returns the existing run and dispatches nothing.

Trusting the registry alone here abandoned a run three seconds after it was dispatched, when `bossctl agents launch` followed an autostart. The abandoned run kept its lease, and the launch's own execution was then refused with `awaiting_predecessor_preservation`.

### A worker is busy for the whole turn, including while it waits on its own background command

`activity` is `Working` from the first turn activity the driver reports (`UserPromptSubmit`, `PreToolUse`, `PostToolUse`) until the driver reports the turn boundary (`Stop`). Nothing in between lowers it: not a balanced tool call, not a long think, not minutes of silence. A `Stop` establishes that the turn ended. The parked activity distinguishes a native background command or declared job (`WaitingOnWork` or `WaitOverdue`) from a known human question or blocking prompt (`WaitingForInput`). A finished turn with neither is `Idle`, eligible for the existing completion nudge and declaration backstop.

Two driver facts make this matter more than it sounds:

- **A Codex background-terminal wait stays inside the turn.** The rollout translator (`engine/driver/src/codex/progress.rs`) announces a command once, when its cell starts (`PreToolUse`), and treats every `wait`/`write_stdin` poll of that cell as a continuation: no duplicate `PreToolUse`, no `PostToolUse` while the command is still running. Polls do emit `ToolPoll`: starting a blocking poll establishes `in_flight`, and a result returning control to the model establishes `yielded`. Both advance the shared semantic progress checkpoint without changing `activity` or balancing the command's tool boundary. The slot stays `Working` until the turn's `task_complete` arrives. A Claude worker's equivalent is a long foreground `Bash` call (one `PreToolUse`, then nothing); a Claude worker that backgrounds a command _ends its turn_ (`Stop`) and is woken by Claude Code when the command finishes, so its parked activity follows the native-task classification below.
- **The durable checkpoint carries the turn, not just the tool.** `work_runs.semantic_tool_condition` (`in_flight` / `yielded` / `idle` / `unknown`) answers only "is a tool call unbalanced right now?", which is `idle` for most of a live turn — between tools or during a think. `work_runs.semantic_turn_condition` (`in_turn` / `ended` / `unknown`, schema 50) mirrors the reducer's turn gate: set to `in_turn` by the main session's turn-activity events, to `ended` by `Stop`, and left alone by everything else. Both columns are persisted from the reducer's latest post-apply state, captured under a dedicated persistence lock (the registry mutex is released before the database write, so the registry and database locks are never nested) (`WorkDb::record_semantic_checkpoint`, `tools/boss/engine/work-db/src/semantic_progress.rs`), so an event the reducer refuses as stale (a `Stop` that arrives after the next turn's tool hook) or does not count (a subagent's tool hooks) never changes them. Both are restored to the slot by `LiveWorkerStateRegistry::seed_semantic_progress` on re-adoption, where the turn condition decides busy-vs-idle: `in_turn` seeds `Working`; `ended` seeds `Idle`; a row from before the column (`unknown`) seeds `Working` only when a tool was in flight and otherwise leaves the slot unknown (`Spawning`) until the next driver event. A balanced last tool call is not evidence that the turn ended, so no `Idle` is inferred from it. This is a one-time gap at upgrade: a worker that was mid-turn in a silent background wait remains unknown (`Spawning`) until its next driver event, for either driver. Checkpoint-seeded slots are exempt from startup-stall promotion, so the 30-second timer cannot turn this uncertainty into `Idle` or `WaitingForInput`.

A re-adopted slot seeded from the tool condition alone reads `Idle` over a worker that is mid-turn in a background wait: the last tool boundary may be an earlier command completing while the turn remains open. Seeding from the turn condition, and re-establishing the rollout tail on adoption (below), is what keeps the pane header at `Working` for such a worker.

A pane going `Terminated`/`Errored` is deliberately NOT mirrored. That is a death signal, and death detection has its own owners with their own corroboration rules — see Convergence below.

### A worker parked on its own work is not "needs input"

`WaitingForInput` / the app’s “Needs input” count mean that a person must act. An idle-prompt notification or finished turn alone does not establish this. With the default-on `native_background_worker_activity` flag, the engine combines stored open operator questions, capability-backed blocking prompts, declared waits, and native background-task records in `engine/live-worker-state/src/parked_activity.rs`. The pill, subtitle, toolbar, durable `waiting_human` mirror and `bossctl agents list` all consume that activity.

| Parked worker                                                                               | `activity`          | Counts as “Needs input”  |
| ------------------------------------------------------------------------------------------- | ------------------- | ------------------------ |
| Open operator question or blocking permission/elicitation prompt, even with background work | `waiting_for_input` | yes                      |
| Native command still running, or declared wait still live                                   | `waiting_on_work`   | no                       |
| Declared wait expired while parked, no re-wake and no native command                        | `wait_overdue`      | no (surfaced as stalled) |
| Native command completed without a wake-up; no other wait or question                       | `idle`              | no                       |
| Finished turn or idle prompt with nothing pending                                           | `idle`              | no                       |

A silent startup likewise does not prove that a person is needed: it remains subject to existing driver-start verification, without fabricating a human-input claim.

An accepted declared wait survives status replies, coordinator prompts, wakeups and subagent activity until its bounded deadline. An expired wait from an earlier, resumed turn does not cover a new park. Blocking prompts and open questions take priority over every wait. The snapshot hides wait captions during an active turn.

Native evidence is driver-specific:

- **Claude:** the transcript’s structured `toolUseResult.backgroundTaskId` opens a task; a matching terminal TaskOutput result or harness-authored queued task notification closes it. Queue records arrive when the command exits, before the model consumes the notification, so a missing wake-up does not leave the task live. Assistant text and ordinary shell output are not signals.
- **Codex:** the existing rollout call/session correlator recognizes yielded cells and running command chunks, then their correlated exit results. The background scan retains this correlation across turn boundaries. A completed JavaScript cell is not proof that its shell command exited.
- **Antigravity:** the existing RUNNING and completion records, including daemon metadata, retain their bounded background-task behavior.
- **Grok, Kiro and OpenCode:** their current progress adapters supply no reliable background-command lifecycle. They do not acquire a synthetic background wait or human-input claim from silence or assistant wording. Grok also disables subagents because its measured hook attribution cannot distinguish child completion from session completion.

The existing incremental transcript scanner performs contained reads, handles partial records and replacement, and polls on the honesty tick. Stop/notification ingress refreshes the native evidence before classification. A positive native observation is usable for at most 60 seconds without another successful scan; each unmatched task also has the existing 45-minute background-work horizon. A positively dead local worker cancels its task evidence. This bounds missing or unrecognized completion records without treating quiet output as proof of death.

The same evidence feeds the existing recurring completion-nudge probe. Suppressing a nudge retains its pending intent; after task completion, failed observation, or expiry, the probe runs again. Periodic reclassification does not advance the semantic progress clock, so it cannot reset stall detection. Disabling `native_background_worker_activity` restores the legacy parked classifier and background-nudge probe; existing Antigravity hang detection remains enabled.

### `live_status` is not the indicator's input

Two unrelated fields are named `live_status`, and neither drives the dot:

1. **`LiveWorkerState.live_status`** — a free-text one-sentence blurb ("investigating why the scroll handler doesn't fire"), produced only by the AI summarizer loop in `engine/live-status-runtime/src/live_status.rs`. It requires a utility-model credential and a transcript tail, and is legitimately `null` while a slot is spawning, before the first summary lands, or whenever the summarizer is unconfigured. It is rendered as the Doing-card _subtitle_.
2. **`live_status` in `bossctl dispatch diagnose` findings** (`doctor.rs`) — the _execution's DB status_, joined from `state.db` into SIG-2 finding details. It is `None` for every finding when the diagnose call had no `WorkDb` handle to join against, so a wholesale-null column there is a projection gap, not evidence about any worker.

A null `live_status`, in either sense, says nothing about whether a worker is alive. Reach for `LiveWorkerState.activity`, `work_executions.status`, and `work_runs.shell_pid` instead.

## Convergence: what happens when the layers disagree

The engine's belief can be wrong. Every path that writes `orphaned` or `abandoned` is _inferring_ death from the absence of a signal — no spawn ack, no pid, no pool claim, no hook — and a degraded network produces exactly that absence for a worker that is perfectly alive.

The rule, implemented in `engine/core/src/worker_readoption.rs`:

> A live worker for an execution the engine believes is dead must either be **re-adopted** or **reaped**, promptly and observably.

| Terminal status                                | Other live execution on the row? | Verdict                                                                                        |
| ---------------------------------------------- | -------------------------------- | ---------------------------------------------------------------------------------------------- |
| `orphaned` / `abandoned` (inferred)            | no                               | **Re-adopt** — withdraw the guess, restore tracking                                            |
| `orphaned` / `abandoned` (inferred)            | yes                              | **Reap** — the replacement owns the row; two workers on one row is the failure being prevented |
| `cancelled` / `completed` / `failed` (decided) | either                           | **Reap** — the record is authoritative, the surviving process is not                           |

The asymmetry is the safety argument: re-adoption rewrites a record and fails recoverably (the ordinary sweeps re-reap it), while reaping destroys in-flight work and cannot be undone.

### What triggers it

- **A hook for a terminal execution** (`app/worker_events.rs`). The strongest evidence available — produced by the worker's own process, in-band, and impossible for stale bookkeeping to forge.
- **The re-dispatch guard** (`orphan_sweep.rs`). Probes `work_runs.shell_pid` before creating a replacement execution. Covers the worker that is alive but quiet — parked inside a long foreground build, emitting nothing to converge on.

Both funnel into `ServerState::converge_terminal_execution`, serialized per run.

### What it emits

| Event                                                 | Meaning                                                                                                                                                                                                   |
| ----------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `live_worker_readopted`                               | A run came back out of a terminal status. `details.trigger` names the detector; `details.prior_status` names the guess that was withdrawn.                                                                |
| `husk_pane_reconcile` with `details.verdict = "reap"` | A surviving worker was torn down. `details.reason` distinguishes `terminal_by_decision` from `superseded_by_live_execution`.                                                                              |
| `redispatch_blocked_live_process`                     | A duplicate worker was prevented. `details.blocking_execution_status` is normally TERMINAL — that is the point, since a terminal row is what every bookkeeping-based guard reads as "safe to redispatch". |

Plus one greppable trace line per direction: `execution terminalized: …` and `execution re-adopted: inferred death disproven by a live worker`.

### A file-tailing driver's "hook" is the engine attaching to its rollout

For a driver whose progress ingress is a file the engine tails (Codex: `ProgressIngress::AgentJsonlFile`), there is no `boss-event` shim and no `events.sock` traffic at all — its settings file carries an empty `hooks` map by design. Every `WorkerEvent` the engine attributes to such a run, and therefore `driver_signal_at`, comes from `engine/core/src/agent_jsonl_progress.rs` discovering the run's rollout under its per-run sessions directory and tailing it. Missing events can reflect absent rollouts, discovery that never attached, or a failure after attachment in reading, dispatch, or persistence. `work_runs.transcript_path = NULL` only means no transcript path was persisted. Use `IngressCheckpoint::Armed` versus `Attached` to distinguish discovery from attachment, and the discovery record for its verdict; absence of historical checkpoint evidence leaves that stage uncertain.

Discovery has no give-up point of its own: it runs until the run is torn down or hits a failure polling cannot cure, and at `DISCOVERY_OVERDUE_AFTER` (120 s) it records itself overdue — on the run's `IngressCheckpoint::Armed` as a `DiscoveryRecord`, and on the dispatch timeline as `file_ingress_discovery_overdue` — and keeps polling once per second, refreshing the checkpoint when rejection diagnostics change. A successful attach emits `file_ingress_attached` with `discovery_secs`; a terminal failure emits `file_ingress_discovery_failed`. The driver-start reap derives its narrative, attention body and error-log reading from that checkpoint. With file ingress, its attention title says "Worker produced no driver signal", and it directs investigation toward ingress diagnostics; an overdue or failed record says the driver may have started and run unobserved. The former 120-second discovery deadline preceded the 300-second reap by 180 s. In the incident, four silent Codex rollouts appeared at 123–126 s, consistent with missing that deadline; three were reaped and one completed before reap. A fifth at 76 s remains unresolved — see [the investigation](investigations/chore-hook-silence-breaker-incident-2026-09-13.md).

### Boot-time tmux adoption: the other half of "empty after restart"

`worker_readoption` resolves a live-vs-terminal contradiction whenever it is
detected — a hook, or the redispatch guard. It never runs unprompted, so a
tmux-hosted worker whose execution is still **non-terminal** (the row was
never wrong) would otherwise sit invisible to `bossctl agents list` from the
moment the engine restarts until it happens to hook. `engine/core/src/tmux_adoption.rs`
closes that gap, once at boot and periodically thereafter, before
`run_reconcile` gets a turn on the boot pass: it enumerates the private
`boss` tmux server, exact-matches each live session's authoritative
`BOSS_SPAWN_TOKEN` (`show-environment`, never the `@boss_spawn_token` option
mirror) against the non-terminal tmux-tracked `work_runs` rows, and rebuilds
the pool slot claim, `WorkerRegistry` entry, `LiveWorkerState` entry
(seeded from the durable semantic-progress checkpoint, turn condition
first — see "busy for the whole turn" above), live-status summarizer, and
**progress ingress** for every match. The last of those is what keeps the
rebuilt slot from freezing at its seeded activity: a hook-callback driver's
shim reconnects to the events socket on its own, but a file-tailing driver
(Codex) is observed only through the rollout tail the previous engine
process held, and that tail died with it. Adoption therefore calls the same
`readopt_progress_ingress` the terminalized-survivor path uses
(`WorkerSpawner::reestablish_progress_ingress`), resuming the tail at the
recorded byte or filing the "Re-adopted worker has no progress ingress"
attention item when it cannot; the `tmux_adopt` dispatch event records the
outcome as `details.progress_ingress`. Without this step every engine restart
would leave every live Codex worker unobserved for the rest of its run. The
periodic sweep re-runs adoption for every live session, so a run whose slot
this process already holds is skipped (`details.progress_ingress =
already_observed`): its tail is already in place, and re-establishing it
would only repeat failures. A matching session whose worker pane
is dead (`#{pane_dead}=1`) is not a live worker: `remain-on-exit` keeps the
session listed after the command has exited, and that is terminal evidence.
The sweep records the pane exit status (and a pane-capture snippet when
readable), terminalizes a still-live execution once, and does not hand the
session to re-adoption — a dead pane must not disprove an inferred death.
A session whose token instead resolves to a **terminal** execution and whose
pane is still live is handed to `worker_readoption` exactly as above, via
the trigger `tmux_session_sweep`, and emits `tmux_adopt` (rebuilt) or the
usual `live_worker_readopted` / `husk_pane_reconcile` events (handed off)
accordingly. A session whose token resolves to no row at all is left for
`engine/core/src/husk_pane_sweep.rs`'s periodic two-pass reap instead of
being handled here.

### Retained worker exits

Confirmed session loss is reconciled independently of the last transcript
event and the activity it left behind: idle and waiting workers can die too.
The engine marks the pane terminated before asynchronous teardown, preserving
the final driver timestamp and summary. A surviving recorded PID still blocks
destructive cleanup for an absent session or mismatched token; it does not
make that missing pane display as working.

The `observed_dead` fence drops buffered hooks until same-run re-adoption or
a later `Alive` inspection restores the activity saved before termination,
falling back to semantic evidence only when no activity was saved. Without
either, activity is unchanged.
Ordinary buffered hooks never clear it. Inferred death that still has a live
PID skips the live-status refresh without fencing hooks or stopping the
status loop; the stale-worker sweep still uses a reversible terminated
display. Confirmed death (an observed pane exit, or inferred absence
whose PID is gone) sets the fence, parks the live-status loop, and stays
eligible for the ordinary death and pool-claim sweeps so the registry entry
and pool claim are released even when the refresh guard noticed first. A
later Alive inspection or same-run re-adoption un-parks the loop on its next wake.
Only engine-inferred or observed-dead terminations can be revived this way;
a driver SessionEnd remains under the authority of the hook stream.

The live-status timer and the stale-worker sweep share one confirmed-death
predicate. The timer checks process/session liveness before using a cached
transcript and again before publishing a model response. Confirmed death
stops the loop, and the registry rejects summary writes after termination.
The app renders that activity in the header and the exited body; it does not
infer death from summary age or viewer attachment.

Before Boss creates its first private-server window, it starts the server and
sets the global `history-limit=2000` and `remain-on-exit=on` defaults. The
former makes scrollback a bounded diagnostic convenience; driver JSONL remains
the durable transcript. The latter keeps an exited worker pane available long
enough for the real tmux wrapper to read `#{pane_dead}` and
`#{pane_dead_status}`. The stale-worker reconciler records that observed exit
status, and the ordinary release path removes the retained session only after
its live `BOSS_SPAWN_TOKEN` exactly matches the durable run identity.

## Hook events are applied in the worker's emission order

`LiveWorkerState.activity` is reduced from the hook stream by
`LiveWorkerStateRegistry::apply_sequenced_event`
(`engine/live-worker-state/src/lib.rs`), and the reducer is simple:
`UserPromptSubmit` / `PreToolUse` / `PostToolUse` → `Working` (with the
tool on `PreToolUse`), `Stop` → `Idle` (or `WaitingForInput` when a
`Notification` preceded it), `SessionEnd` → `Terminated`. There is no
"turn gate": a `PreToolUse` after a `Stop` is a new turn, whether or not a
`UserPromptSubmit` came first. It must be, because Claude Code wakes a
stopped session **on its own** when a background command finishes, and
that resumed turn opens with tool hooks and no prompt.

What can go wrong is ordering. The events-socket accept loop
(`engine/app/src/app/events_accept.rs`) dispatches every connection on its
own task, so two hooks the worker emitted in order can reach the reducer in
either order — and the race is not symmetric. A turn boundary persists the
transcript path and folds the transcript into the run's cost snapshot (a
bounded settle loop with sleeps, plus transcript reads and DB writes whose
latency is not bounded by those sleeps) on its way to the reducer; a
`PreToolUse` goes almost straight there. When a `Stop` is slow and the
re-woken turn's first `PreToolUse` is fast, the `Stop` lands second and
rewinds the slot to `Idle` with no tool — and it stays that way until the
next hook, which for a multi-minute `checkleft run` is the whole run.

The 2026-10-15 "Idle while visibly running `checkleft`" incident is
**consistent with** that race but the race is not proven to be its cause:
the engine log lines for the incident window (`hook event received`, `hook
payload arrived at dispatcher`, `dropping hook fan-out`) were not available
when the fix was written. The settle loop's sleeps alone (~200ms) are far
shorter than the minutes the pane stayed Idle, so a delay that long would
have to come from elsewhere in the `Stop`'s ingress (transcript read, DB
lock contention). Another unruled-out cause is the shim's resilience path:
after its roughly ten-second connection retry budget, it appends the hook
to `.boss/events-pending.jsonl`, exits successfully, and retries delivery
on the next hook. A concurrent drain waits for the buffer lock instead of
stranding the current hook, and a non-empty buffer still uses the same
connect-retry ride-through so an engine restart does not skip the head
record. A buffered `PreToolUse` may therefore arrive with `PostToolUse`
after the entire long command. Check shim stderr for
`buffering event for later delivery` and the pending file for that payload.
An engine `hook event received` followed by `dropping hook fan-out`
distinguishes a slot-less drop from shim buffering; `hook payload arrived
at dispatcher` confirms dispatch. Missing receipt alone cannot distinguish
buffering from a hook that never fired. Every `Stale` refusal logs
`ingress_seq` and `last_applied_seq`, proving reducer reordering, but not
by itself proving the cause of the historical incident. The incident's
engine logs and original pending buffer require coordinator investigation;
neither delivery failure nor slot-less dropping is repaired by ordering.

Three things close the ordering hole:

- **Accept order is emission order, and the reducer honours it.** The
  `boss-event` shim connects synchronously from inside the driver's hook,
  so the order the accept loop sees connections is the order the worker
  emitted them. The loop stamps that order as `ingress_seq` before spawning
  the task; the registry remembers the newest sequence it applied per slot
  (`LiveWorkerStateRegistry::apply_hook_event`) and treats an older event as
  late (`ApplyEventOutcome::Stale`). A late event does not touch `activity`,
  `current_tool` or the display timestamps, and does not trigger the
  live-status loop's `Stop`/`PostToolUse` refresh. Hook events are
  incremental, though, so late events still contribute: a late
  `Notification` repairs only an Idle slot whose newest `Stop` was its
  first clearing event. An earlier `PreToolUse` or `Stop` consumes it;
  Errored and Terminated slots are never repaired to waiting. A late
  `Stop` reports the turn boundary it opened (below), and stale main-session
  activity can consume an older boundary without changing the display.
  Liveness bookkeeping (`record_driver_signal`) already happened at ingress.
  Unsequenced callers (the Codex stdout reader, engine-synthesized events,
  tests) keep the always-apply `apply_event`.
- **The live-state transition and its durable projection run before the
  slow half of ingress.** `dispatch_live_worker_state`
  (`engine/app/src/app/worker_events.rs`) applies the event, broadcasts,
  and mirrors the awaiting-input state onto the execution row, and only then
  persists the transcript path and captures cost. The row write is decided
  from the pane's activity at write time, inside a gate that serializes the
  writes, so an older handler that stalls can never leave `waiting_human`
  over a pane that has since moved on.
- **A declared wait survives turns until its bounded deadline.** A wait
  (`boss propose wait`) reserves time for a background job. Status replies,
  coordinator prompts and wakeups do not consume it or extend its deadline.
  The worker renews only when the job needs more time. The live snapshot
  hides the wait caption during an active turn and keeps blocking prompts
  visible.

  Completion checks the active wait before recording a nudge: while the
  declaration is active, checks consume no consecutive or total breaker
  strikes and do not clear earlier legitimate strikes. A renewal replaces
  the deadline and charges its full duration against the existing
  per-execution cap. The two-hour declaration limit, cumulative cap, expiry,
  teardown cleanup, and other safety checks still apply.

  Expiry does not itself run a timer callback or fail the execution. With
  `declared_wait_resume` enabled (default on), the existing idle observation,
  completion recheck, or 10-second liveness pass sends one non-interrupting
  fallback prompt at or after expiry, without the completion ladder's extra
  silence grace. The prompt asks the same worker to check its pending result
  with its native tools. This is an idle-worker safety net: a wait declaration
  is protection, not a completion service or a promise to wake the worker.
  Native waits and live tools remain owned by the driver.

  Delivery requires an ended turn with an idle tool checkpoint, a live
  execution, no operator hold or unresolved worker blocker, and the latest
  accepted wait generation. Unknown checkpoints and permission prompts are
  ineligible. Reservation and the final transport preflight recheck activity,
  renewed deadlines and completion. Human input that resumes an expired idle
  wait consumes the fallback even if it wins before delivery.

  `execution_wait_resumes` records the wait id, probe id, latest evidence time,
  state and detail. `queued` and confirmed pre-write failures can retry on an
  existing observation; `writing` or `written` cannot be blindly resent after
  restart. Only observed main-session activity records `resumed`. A successful
  transport write alone never clears `wait_overdue`. Trace messages prefixed
  `declared wait resume:` distinguish skipped eligibility, queue ownership,
  transport outcomes and actual resumption, with wait and probe identities.
  Adoption restores the latest durable wait and its original deadline and
  charged duration; it does not require an in-memory nudge intent.

  Turning `declared_wait_resume` off at runtime withdraws queued fallbacks and
  restores the previous completion path, leaving declared durations intact.
  In that path the merge poller retains a `WorkerWait` nudge intent and calls
  `recheck_background_nudge` on subsequent sweeps. Once activity, mid-turn,
  live-child and build-wait guards permit it, that path re-enters
  `nudge_or_park`. Three identical nudges are allowed; the next eligible
  attempt trips the breaker and calls `fail_for_unproductive_nudges`, without
  sending a fourth nudge or requiring a new Stop. This explains how the
  2026-11-07 status-question incident could fail at 03:25:24 UTC after its
  last Stop at 01:49 and wait expiry at 02:19:17: the retained sweep used the
  three earlier strikes. It was the same nudge breaker, not a separate wait
  timeout. There is no fixed 66-minute post-expiry delay in this path. The
  exact sweep timing and suppression observations require the incident
  engine logs; the historical transcript alone cannot establish which guard
  or sweep delay accounted for that interval.

## Delivery bookkeeping never fails a live, productive worker

The engine reaches a running worker by typing into its pane, and it counts what became of each auto-nudge ([worker prompt delivery](worker-prompt-delivery.md)). That count is bookkeeping about the engine's own writes. It is not evidence about the worker, so it obeys these rules:

- **A turn the engine cut short is not the worker stopping.** The boundary an interrupting probe produces (the `Escape` that ends the in-flight turn) belongs to the interrupted turn, whenever the engine gets to apply it. It does not run the "idle without a PR" decision, does not take the incoming probe's reply claim, and so cannot queue a nudge. A boundary the reducer refused as out of order is read this way only for a run that holds an interrupting delivery claim and only when the worker emitted it before accepting the probe's prompt (`ingress_seq`); without such a claim it is handled like any other boundary.
- **An engine probe displacing a nudge is not a delivery failure.** A nudge whose reply turn was interrupted by another engine probe (`NudgeDelivery::Displaced`) comes off the count with no failure strike and is issued again once the interrupting probe's turn ends. No number of description edits or coordinator probes can add up to a failed execution.
- **Brief edits do not interrupt.** A `[task-update]` notice is delivered at the next point the driver takes input (parked prompt, tool boundary, or turn boundary). It never sends `Escape` into a running build or tool call.
- **A worker that is mid-turn, or has run tools since the nudge, is not failed for delivery.** When deliveries keep failing for such a worker the engine files an attention item and leaves the execution, its pane and its workspace alone.
- **A delivery failure that does end the attempt keeps the work.** Only a worker showing no sign of life is failed for undeliverable nudges, and that teardown preserves the workspace's uncommitted changes under `preserved/<execution>`. The next attempt for the work item restages them rather than starting from the base.

## One ordered path for the engine's own messages

A turn the worker spends answering something the engine typed into its pane is a turn the engine asked for. The engine must not cut that turn short to deliver another message of its own, and it must not read the result as the worker, or the pane, having failed.

The engine originates two kinds of message to a running worker without anyone asking for that delivery: the completion ladder's auto-nudges, and the `[task-update]` notice sent when the name or description of an active task is edited. Both travel the run's probe queue (`pending_probes`, `engine/app/src/app/probes.rs`), tagged with a `ProbeOrigin`, and share the run's single in-flight slot. The rules:

- **One at a time, in queue order.** A message is written, the worker answers it, and the turn boundary that ends that reply turn delivers the next one. Each is delivered once. An engine message is also refused while an earlier engine message is still queued, even when the in-flight slot is empty (`try_reserve_specific_probe_for_delivery`); a delivery somebody explicitly asked for keeps its priority.
- **A reply turn is never interrupted by an engine message.** Neither auto-nudges nor `[task-update]` notices send `Escape` into a reply turn; when the run's in-flight slot is held, `try_reserve_specific_probe_for_delivery` refuses the claim for an engine-originated probe, and it stays `queued` for the boundary. Nothing is sent to the pane, and the probe that was being answered is settled `replied` at its boundary as usual. A `[task-update]` notice also never sends `Escape` into the worker's _own_ turn: it routes through `dispatch_probe_now`, which types straight into a parked prompt, buffers into a mid-turn composer without interrupting any running build or tool call, or stays `queued` for the next boundary when mid-turn input is refused.
- **A waiting message is not a failed delivery.** A queued nudge reads as "not shown yet": the ladder issues nothing and counts nothing, and its five-minute give-up (`NUDGE_DELIVERY_DEADLINE`) is taken only while the worker is idle, whereas the boundary that ends the reply turn writes the waiting nudge as part of that same boundary. The count of consecutive undelivered nudges that fails an execution is therefore reached only by deliveries that really failed: a pane that takes the text and starts no turn, a driver that is gone, a released pane.
- **Edits are folded.** At most one `[task-update]` notice waits per run. An edit made while one is still queued is merged into it (`queue_task_update_probe`), so the worker gets one re-read prompt describing the change from the task as it last saw it to the task as it now reads. An edit that puts the task back as the worker last saw it withdraws the waiting notice (`dropped`). A notice that has already been written into the pane is not rewritten; a later edit queues a new one behind it. A notice that was claimed for delivery but not written — a declined or failed pane write — is put back on the queue in the same step that releases the delivery claim, and merged with any notice queued meanwhile: the older edit first, the later probe id settled `dropped`. If those edits cancel out, both records are `dropped` and nothing remains queued.
- **A notice that could not be written mid-turn is not lost.** If another probe is in flight or the driver refuses mid-turn input, the notice stays `queued` and folds subsequent edits until the worker's next boundary.

A probe somebody asked for (`bossctl probe`, `agents send`, a coordinator) is a deliberate preemption and keeps the older rule: it may take the slot from a probe that has been submitted and is only awaiting its reply, and the displaced probe is settled `orphaned` with "reply turn interrupted by probe …". If that probe was an auto-nudge the ladder still reads it as not delivered. That is an operator's choice, made one probe at a time; the engine no longer makes it on its own.

The failure this replaces (2026-12-01): a worker was starting on a task whose description was edited four times in a few minutes. Each edit's notice interrupted the turn in which the worker was answering an auto-nudge, each interrupted nudge was counted as undelivered, and the execution was failed with "auto-nudge delivery failed 3 times in a row … reply turn interrupted by probe" although the worker was healthy and every message had reached it. The notice was then written outside the probe queue (`send_input_to_worker`), which is why nothing ordered it against the nudge.

## Rules of thumb for future work here

- **A dead pane is terminal evidence.** `remain-on-exit` keeps a tmux session listed after its worker command has exited. `#{pane_dead}=1` must not be treated as a live worker, and it must not disprove an inferred death.
- **Never make a liveness decision from derived bookkeeping alone** when the decision is irreversible (killing a worker) or duplicating (spawning a second one). Corroborate with `work_runs.shell_pid` via `engine/core/src/durable_liveness.rs`.
- **`Unknown` is not `Gone`.** A worker with no recorded pid is mid-spawn, not dead. `WorkerProcess::Unknown` and `PaneReleaseOutcome::NoLiveWorker` both exist to keep that case from being read as death — treating it as death reaps live-but-slow spawns and releases cube leases out from under workspaces a worker is about to occupy.
- **`EPERM` means alive.** `kill(pid, 0)` returning `EPERM` proves the process exists.
- **A pid is a durable number, not a durable handle.** Once the OS recycles it — macOS wraps at ~99999 — the same integer names an unrelated process, and the reap signals its whole process _group_. Anything that signals a process or restores state from the pid must use a bounded probe (`probe_execution_worker_within`, `probe_work_item_worker`), which declines to answer once the run row ages past `REDISPATCH_PID_TRUST_SECS`. The unbounded `probe_execution_worker` is only for callers whose failure direction is to decline to act, where a stale pid costs a missed reconciliation rather than a killed bystander.
- **Never infer activity from pane output or timers.** `activity` is reduced from the hook stream, in emission order (`ingress_seq`). If a pane looks busy while the slot says `Idle`, the bug is in ingress ordering, the reducer, or — after an engine restart — the re-adoption seed or a tail that was never re-established; fix that, not the symptom.
- **A balanced tool call is not a turn boundary.** `semantic_tool_condition = idle` says no tool is unbalanced; only `semantic_turn_condition = ended` (a driver `Stop`) says the worker is parked. Anything that restores or classifies a slot's activity from durable state must read the turn column, and a Codex worker polling its own background command — with a turn that remains open across blocking and yielded polls — is `Working`, not idle and not stuck.
- **Don't lengthen a timeout to fix a contradiction.** A longer spawn-ack window narrows the race without closing it, and leaves the system with no answer for the times it still loses.

## Worker terminal protocol

Standard workers use the same directive in their brief and written rules: finish the work, publish with Cube, verify the published head, submit `boss propose pr-created --url <PR URL>` and observe acceptance, then submit `boss propose done` last. Revisions report their newly published contribution to the existing PR. No-change and blocked outcomes without a publication submit only `done`. No-change completion still waits for the driver's terminal boundary and command evidence. Review and automation result channels retain their specialized contracts.

`worker_terminal_protocol` defaults on. Its effective policy enables both PR proposal consumption and terminal declaration acceptance, even when `worker_proposals`, `pr_created_proposals_seam`, or `run_done_proposals_seam` has a persisted false override. Those three legacy flags also default on. Local launch, SSH and spoke prompt/rules preparation, proposal application, Stop, completion rechecks and pending-finalization recovery use this policy. PR reporting remains nonterminal; association validation, revision contribution checks and the unanswered-ask backstop still apply.

For rollback, `bossctl flags set worker_terminal_protocol false` restores legacy instructions and the consumer policy selected by the three legacy flags, without changing their overrides. With no overrides, those legacy defaults remain on. To restore the original declaration-free policy, first set `pr_created_proposals_seam` and `run_done_proposals_seam` false, then set `worker_terminal_protocol` false. The master protocol keeps both consumers enabled until the final switch. Drain or rebrief workers before changing their completion contract. Restore normal mode with `bossctl flags set worker_terminal_protocol true`; no restart or database edit is required. Already accepted proposals remain durable and idempotent, including declarations awaiting finalization after an engine restart.

Acceptance coverage runs the real `boss` executable against private engine sockets with kernel peer attribution and the production submission, database and finalization handlers. GitHub, workspace and pane collaborators are deterministic. The registry drives Claude, Codex, Bedrock, Grok, Agy, Agy third-party and Kiro cases, including actual written rules in both brief sizes and Codex polling guidance. Primary, revision, no-change and blocked cases, all sixteen flag combinations, refusal/retry, duplicate reports and restored engine state are covered by `app_test`'s `worker_terminal_protocol` tests. This is isolated protocol acceptance, not live model-provider or SSH-host certification; Goose and OpenCode are not registered drivers. `runner_test` covers real brief composition, and `completion_test` covers proposal consumption, contribution checks and the nudge backstop. Inference recovery remains a separate compatibility path. PR artifact/prose readers now require the rollback policy described below.

### The completion-report limit ends a run, it does not strand it

A run may submit 8 proposals of one kind and 32 in total before the engine treats it as a loop. The allowance starts again whenever the engine or the owner sends the same run back for more work: plan review findings, the owner sending a plan back, a dismissed plan, a task-update notice, or a message to the worker. Nudges do not restart it, and neither does an engine restart. For a remote worker the hub owns the count; the spoke only bounds what the hub has not answered yet.

A completion report refused at the limit is recorded in `run_report_limits`, in the transaction that refuses it. The engine then settles the run itself, with no further step from the worker:

- It checks the refused report under all the other rules. If the deliverable is valid, the report is accepted and the run finishes normally.
- Otherwise the run ends as blocked with a question to the owner, and its slot is released.
- If the check cannot be completed (a database or GitHub error), the pending-finalize sweep retries it every 30 seconds. After 5 minutes the run ends with the question anyway.
- An operator hold, or a plan waiting for the owner's decision, postpones the deadline.

An open worker-blocked attention does not hold this back, although it does hold back the nudge and stuck-run backstops. `run_report_limit_resolution` (default on) is the kill switch: off, a report at the limit is refused and nothing else happens.

### PR report retirement and compatibility window

`proposal_only_pr_reports` defaults on and takes effect only while `worker_terminal_protocol` is on. Completion ignores PR artifacts and driver final-message PR prose, skips remote collection of `PrUrl`, and ignores legacy-origin candidates staged before a live toggle. Shared review, triage and follow-up structured outputs are unchanged. Hook observations and cold PR discovery retain their separate recovery policy; disabling self-reported readers does not retire inference.

A declared PR delivery, including a revision, requires an applied `pr_created` proposal belonging to that execution. Association is checked against the work item's branches or the revision chain root's bound PR. An inherited binding, artifact, transcript URL or cold lookup cannot replace the report. Submission finalization, Stop and poller recovery use the same resolver. Missing, rejected, malformed or unrelated reports fail delivery visibly; transient association lookup failures retain the declaration for retry. Duplicate reports remain idempotent and persisted reports survive restart. No-change and blocked outcomes retain their existing handling and require no PR report.

The production trial was reviewed and reader retirement approved by the repo owner on December 21, 2026. The recorded review reports 151/151 completed executions through proposals in the preceding 24 hours, with no pre-upgrade live workers remaining. Its 72-hour comparison reports 522 proposal completions and four other completions, all older than 24 hours: three normal review completions (two review-guide Stop paths and one review artifact), and one Grok revision on [PR #5249](https://github.com/spinyfin/mono/pull/5249) closed through `stop_sha_delta` after publishing without a proposal. That isolated fallback was explained and had not recurred in the reviewed window. These are the approved trial observations, not measurements made by the completion tests or a claim of live provider certification.

The compatibility window lasts until legacy rollback is explicitly retired. Old implementations, artifact paths, driver producers and transport support remain available; nothing is deleted. All pre-upgrade workers were drained at approval. If an old worker is subsequently resumed or legacy instructions are enabled, use rollback before it completes: policy follows the current runtime flags, not the age of an already-delivered prompt.

For reader-only rollback, run `bossctl flags set proposal_only_pr_reports false`. It immediately restores PR artifact/prose reads, remote PR collection, staged legacy candidates and the previous bound/staged/cold declared-delivery fallback, including revisions. It keeps proposal instructions and consumers enabled. Alternatively, `bossctl flags set worker_terminal_protocol false` disables the new restriction and restores the legacy instruction/consumer policy. The three legacy seams still default on; restoring their former all-off policy also requires setting `worker_proposals`, `pr_created_proposals_seam` and `run_done_proposals_seam` false. Neither rollback deletes accepted proposals or undoes terminal transitions. To re-enable reader retirement, drain or rebrief legacy workers, then enable both `worker_terminal_protocol` and `proposal_only_pr_reports`. No restart or database edit is needed.

### PR inference is recovery-only

`pr_inference_recovery_only` defaults on and is effective under
`worker_terminal_protocol`. Hook capture, cold branch lookup, poller
rechecks and repair sweeps may record PR evidence, but they do not by
themselves complete a run. The final transition accepts either an applied
`boss propose done` declaration or an attributed recovery: a confirmed
dead worker, or the stable-idle unanswered-declaration backstop. Liveness
comes from the live registry plus the durable `work_runs.shell_pid` probe;
`Unknown` is never permission to complete. Active workers,
liveness-unknown workers, declared waits, operator holds, tools in flight
and live delegated descendants defer to the existing declaration ladder.
The authority decision is rechecked after asynchronous PR reads,
immediately before the terminal write, so a worker that appears while those
reads are in flight is not reaped. Binding repair restores an association
only; it never completes a run.

The default-branch base guards answer to the same authority: a run it does not
cover is deferred to the declaration ladder before they can park or fail it.
A cleared conflict or CI signal retires its attempt only after a completed
transition; with the switch off it retires the attempt first, as before.

Recovery outcomes are counted as
`completion_recovery.<source>.<reason>.<outcome>` with `attempted`,
`deferred` and `completed` outcomes. Sources are `hook`, `cold_lookup`,
`bound_pr`, `proposal`, `poller`, `late_sweep`, `abandoned_branch`,
`binding_repair` and `undeclared_backstop`. Finalize-source mapping:
`stop_staged` and `stop_driver_fallback` are `hook`; `stop` (the
branch-keyed Stop lookup) is `cold_lookup`; `stop_proposal` is
`proposal`; other `stop*` sources and `metadata_only_fix` are
`bound_pr`; `pr_recheck*` (including `pr_recheck_proposal`) is
`poller`; `pr_recheck_late` is `late_sweep`; `run_undeclared_pr` is
`undeclared_backstop`. Reasons include `worker_gone`, `worker_active`,
`worker_liveness_unknown`, `worker_wait`, `operator_hold`, `tool_in_flight`,
`live_descendants`, `unanswered_declaration`, `non_delivery_declaration`,
`binding_repair` and `pr_discovered`.

For rollback, `bossctl flags set pr_inference_recovery_only false` restores
the previous PR-state inference decisions while retaining association,
base, revision-contribution and teardown guards. Setting
`worker_terminal_protocol` false also disables this switch.

## Idle workers after recording a PR

Recording a PR is not a completion declaration: workers may continue checking
CI or editing their branch. Live executions with an applied `pr_created`
proposal remain in the merge poller's completion recheck set even after the
task has a bound PR. The completion handler also retains its declaration
question during the initial silence window, so an idle prompt needs no further
Stop event to advance the ladder. The durable query restores this coverage
after an engine restart. Binding replaces the produce-a-PR intent with a
recurring declaration check; it does not remove all sweep-tracked state.
An unresolved missing-declaration attention parks the run and removes the
recurring intent until a later event observes that the attention was resolved.

The existing 20-minute silence window and three asks, at least one minute
apart, apply to primary implementations. Each ask names `boss propose done`.
Open turns, running tools, delegated work, declared waits, and operator holds
continue to protect active workers. After unanswered asks, a primary task or
chore implementation with its own verified, applied PR proposal closes through
the normal PR review transition and releases its worker resources. Its PR
stays bound; `run_undeclared_at` and an attention item distinguish this backstop
from an explicit declaration. Eligibility is revalidated after asynchronous
PR reads, before review admission, and before the terminal write. Resumed
activity, a declared wait or a hold aborts closure and retains the recurring
check. A failed close parks visibly with attention rather than resetting the
ask ladder. Runs with only an inherited PR retain the
existing park behavior, including revisions without contribution evidence.

Previously PR binding removed the execution from PR detection before the
initial silence window elapsed, and no retained nudge intent replaced it.
The stale-worker sweep intentionally inspects `Working` workers, so a live
worker parked at its prompt could remain attached indefinitely.

### When the driver never reports the boundary

The question above is asked only at a driver-reported Stop with no tool in
flight, and an in-flight tool counts as activity. Both protections are right
for a worker that is mid-turn, but neither has a bound of its own. A driver
that never reports the boundary therefore held the question forever, with no
strike, attention or reap. That happened on 2026-12-14 with an `agy` chore
(see [the investigation](investigations/run-done-nudge-miss-agy-2026-12-14.md)).
`agy` turns a command that outlives the tool's wait into a background task: its
`PreToolUse` stays unbalanced until the command exits, and the parent's
`Stop{fullyIdle:false}` is not a boundary. The stale-worker sweep and the hung
diagnostic both read that in-flight tool as healthy, so nothing else raised a
signal either. The hung diagnostic now bounds this; see
[Open tool calls](#open-tool-calls).

With `run_done_stuck_run_backstop` (default on), once the driver has sent no
hook for 45 minutes (`STUCK_RUN_HORIZON_SECS`, the build-wait and
background-child bound), or for 20 minutes with the last tool completed, an unobserved boundary or in-flight tool no longer
holds the question. Tool completions, polls, model progress and subagent hooks
all reset that clock. The engine queues `boss propose done` as a
non-interrupting probe that the pane posture guard writes into a parked
prompt or a buffering composer. Drivers that reject mid-turn input keep it
queued for their next boundary. The ask is a normal strike on the declaration
fingerprint only when queued; transient queue refusals are retried without a strike. The 20-minute idle-tool bound leaves time to ask and park before the stale sweep can reap at 30 minutes. With the switch on, the stale sweep skips executions stamped `run_undeclared_at`, preserving the parked pane and lease until the park is lifted. Confirmed declaration asks can yield their reply slot to later questions without a Stop.
If the driver sends nothing back within `NUDGE_DELIVERY_DEADLINE` (5 minutes),
the question could not be queued or confirmed within that bound, or the breaker trips, the run parks in
`waiting_human` with `run_undeclared_at` and a "Worker went silent without
declaring itself done" attention. Lease and pane stay attached, and a late
declaration clears both records as usual. The run is never closed into review
on this path, because closing requires the idle boundary that is missing.
Declared waits, operator holds and unresolved blocker attentions still
suppress and withdraw queued declaration asks and clear old ask debt. Parking also withdraws undelivered questions so they cannot arrive later. Turning the flag off restores the unbounded Stop wait.

## Suspected hung drivers

The engine publishes a separate `hung_since` diagnostic and a “Worker hung”
attention. The diagnostic itself does not change the hook-derived activity or
execution status, though `hung_wait_probe` retries failed wait-probe deliveries
with backoff and escalates a still-hung worker through shared recovery after
repeated delivery failures (gated by `hung_wait_probe_retry_escalate`, default
on). The app shows “Hung” on the Doing card and worker pane, so an operator can
inspect, interrupt, or restart the session without treating silence as a
confirmed failure. The ten-second activity sweep reconciles the warning; resumed
progress, a running tool, a declared wait, an operator hold, or release of the
worker clears it.

The diagnostic is calculated by `hung_worker::hung_since` from the registry's
semantic checkpoint, using the stale-worker sweep's classifier. It is added
when building a live snapshot, rather than stored in the reducer's raw display
state. Consequently, ingress broadcast deduplication must compare the diagnostic
before and after applying progress as well as comparing raw display fields.
`ToolPoll`, `ModelProgress`, and repeated `PostToolUse` can clear a warning without
changing `activity` or `current_tool`. Dropping those updates leaves the board
showing an old warning while a fresh CLI snapshot and the sweeps see progress.
The periodic attention reconciler is not a substitute: a snapshot can publish
a warning between two healthy sweep observations, so its sweep-to-sweep comparison
need not see the transition. Healthy timestamp-only updates remain deduplicated.

Clicking an attention-state Worker icon sends `recheck_worker_liveness` for
that execution. The engine reuses process/session death corroboration, declared
wait reconciliation, and the snapshot's hang classifier against current driver
progress. The app shows “Checking…” until the correlated reply arrives; unrelated
pushes do not finish the check. A failed or disconnected check leaves the last
verdict visible with an inline error until recovery or feed reconnection. Both
the recheck and the timer reconcile persisted hung attention through the same
liveness pass. The click itself and pane repaint timestamps are never evidence
of recovery. Normal progress pushes still clear warnings without a click.
Transcript output clears a warning only when driver ingress recognizes it as
semantic progress (for example model output or a completed tool); arbitrary
transcript text is not a liveness signal. Hook-only drivers do not expose every
model token, so visible streaming text alone need not clear their warning.

With fresh tool progress the stale-worker classifier is healthy; a blocking or
yielded command is protected even with an old checkpoint. The idle-park sweep
uses the same reducer's `Working` turn state and defers while it is mid-turn.
Neither sweep consumes the app's retained `hung_since` field, so a stale warning
alone cannot reap or idle-park a worker. A silent, tool-idle Rich worker reaches
the token-verified auto-reap deadline once past `DEFAULT_AUTO_REAP_THRESHOLD_SECS`
(matching `DEFAULT_STALE_THRESHOLD_SECS`, or the legacy two-hour
`LEGACY_AUTO_REAP_THRESHOLD_SECS` when `hung_wait_probe_retry_escalate` is off).

Only a Rich driver with a confirmed open turn and an idle or yielded tool state is
eligible. Unknown state, ended turns and permission waits are exempt, and so are
blocking tool calls up to the limit in [Open tool calls](#open-tool-calls). Codex poll results persist a yielded checkpoint: the command is still
running, but the model must respond within 900 seconds. Starting the next poll
restores the blocking exemption until its result returns. Yielded commands remain
protected from the destructive stale-worker sweep.
Codex model-message/reasoning events advance progress, but `token_count`
records do not, including unchanged usage during retries. Notifications, including
Grok background task completions, do not advance the semantic deadline. Hook-only drivers
provide tool/turn boundaries rather than token-level output, so their warning
is necessarily a suspicion based on that coarser evidence.

The thresholds are 600 seconds before any tool has completed and 900 seconds
after a tool completes within the current prompt; prompt submission resets the
in-memory tool-completion marker. This threshold is approximate after restart:
completed-tool history is not restored, so an idle checkpoint uses 600 seconds
until another tool completes. A persisted yielded checkpoint always uses 900
seconds. These are warning thresholds, not termination deadlines.
They use the 2026-10-27 transcript measurement: 3,454 completed, never-reaped
Codex sessions (September 10–October 27), 1,500 sampled Claude sessions out of
3,829 (September 27–October 27), and 647 Grok sessions (September 10–October 27).
Observed prompt/tool-result gaps were at most 268 seconds for Codex (128 for
first response), 608 seconds per Claude request (984 for the worst
single-request gap), and 413 for Grok; p99.9 was 75–165 seconds. The 600-second
initial warning exceeds the observed Codex first-response maximum; 900 seconds
after a tool leaves additional room for the slower Claude sample. Neither is
a guarantee: the 984-second Claude outlier exceeds the latter threshold.

At 600 seconds, recovered stalls affected 3.9% of Codex, 5.3% of Claude, and
6.8% of Grok sessions. Long gaps involved retries/errors; a Grok stream could
stall for 3.4 hours. Those observations justify an inspect/restart warning
rather than killing a worker at the new threshold. Tool duration is not model
latency: Claude Bash reached 2,991 seconds and Grok tools 900 seconds, so tools
are not held to these model-latency thresholds. These measurements come from
the local transcript survey; the detector's boundary tests use synthetic clocks
and do not claim to repeat that survey.

### Open tool calls

No open tool call is silent without limit (kill switch `bounded_tool_hang_probe`,
default on; off restores unbounded in-flight silence, and only calls already
moved to the background stay protected from recovery). The engine only ever
asks: the stale-worker sweep still reads both `in_flight` and `yielded` as
healthy and never reaps them.

- **Moved to the background.** When an `agy` transcript reports a call running
  as a background task, the liveness tick records that call as `yielded` and
  persists it, so a restart of an `agy` run restores it the same way. Other
  drivers' restored `yielded` state follows their later hooks. After a restart
  that restored `in_flight` without call identities, the same transcript row
  releases it, unless the launch is a daemon. Recording this does not advance the progress stamp. The 45-minute live
  background task exemption still applies; once it expires, the yielded rule
  asks after 900 silent seconds.
- **Foreground.** A call still `in_flight` is asked about after two silent hours
  (`OPEN_TOOL_HANG_LIMIT_SECS`), for any driver and fidelity, including a
  restored checkpoint whose turn state is unknown. That is over twice the
  longest tool call in the sample above and equals one declared wait.
- **Declared waits and holds** suppress the question as usual. A worker running
  a long build answers the question by declaring a wait.
- **Nothing is destroyed.** A worker with an open call is never sent an
  interrupting question, and three failed deliveries do not recover it: the
  hung attention stays up and the question is retried an hour later. A driver
  that rejects mid-turn input therefore gets no in-pane question while its call
  is open, only the attention.

The sweep logs, at most every 30 minutes per execution, why it treats a silent
worker as healthy (tool state and age), and a dropped `agy`
`Stop{fullyIdle:false}` is logged at ingress.

### Recovery liveness after an engine restart

The recovery-only PR completion adapter consults the live worker registry first,
then the durable local shell pid. A missing process is
accepted as death however old the run row is, unless recent hook activity for
that execution contradicts it. An existing process is trusted only for run rows
within `REDISPATCH_PID_TRUST_SECS` (one hour) of `finished_at`, or `created_at`
when unfinished; the window is not extended by heartbeat activity. An older run
whose pid still exists therefore has `Unknown` liveness, because the pid may
have been recycled. This fails closed: PR discovery cannot authorize
confirmed-dead recovery for that run. The stable-idle unanswered-declaration
backstop remains available and rechecks holds, waits, tools in flight, and live
delegated descendants before closing. The age bound on an existing process must
not be removed without a process-start identity check.
