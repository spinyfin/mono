# The `critical` priority

`critical` is a fourth urgency level for tasks, chores and investigations, above `high`. It exists for one situation: the human owner has decided a fix must run _now_, and the ordinary queue would make it wait. On 2026-10-15 a fix the owner had declared critical sat `ready` for about 12 minutes behind the interactive concurrency cap while lower-priority work that had queued later kept the slots; setting `high` did not help, because `high` does not get ahead of the cap. `critical` does.

Because it bypasses capacity limits, only the human owner can set it. Everything automated — the coordinator session's CLI tier, workers, engine sweeps, automations — is refused by the engine, not merely by the UI.

## What it does

A work item at `critical`:

- **Dispatches ahead of every non-critical item**, regardless of dispatch class, execution-level priority, queue order or age. Multiple critical items dispatch oldest-first by execution creation time, before dispatch class or execution-level priority.
- **Is not held by the interactive concurrency cap** (`bossctl dispatch concurrency`). It takes any idle slot up to the worker pool's own capacity, the hard ceiling. If the pool is completely full it is next in line ahead of everything else. Running workers are never preempted or killed for it.
- **Still dispatches under an operator dispatch pause** (`bossctl dispatch pause`). Everything else stays held, and the pause state and reason are unchanged. A _breaker_ pause (the spawn-capability circuit breaker) still holds it: the spawn path is broken, so an urgent row would only burn another attempt against it.

The cap and operator-pause exemptions also apply before an execution exists: admission preview, confirmed drag-to-Doing, and force-start all admit eligible critical main-pool work. Orphan recovery uses the same pause evaluation. These paths still report a breaker pause.

What it does not do: it does not clear unmet dependencies, chain holds, a blocked status, or any other eligibility rule. It changes only ordering and the two capacity gates above.

## Who can set it

The engine resolves a caller tier for every work-item write from process ancestry — the same distinction it already records in `last_status_actor`:

| Caller                                                              | Tier     | May set `critical`? |
| ------------------------------------------------------------------- | -------- | ------------------- |
| `boss` CLI from your own terminal, or the Boss app                  | `human`  | yes                 |
| `boss` CLI run from the coordinator session (descends from its pid) | `boss`   | no                  |
| `boss` CLI run from a worker pane (registered worker pid)           | worker   | no                  |
| Engine sweeps, automations, follow-up minting                       | `engine` | no                  |

A refused write fails with an error naming the tier that tried it. Lowering from `critical` is an ordinary priority change, allowed for any caller that can change priority. Re-asserting `critical` on a row that is already critical is not a raise and is not refused.

Derived chores never inherit it: a follow-up chore minted from a deferred-scope attention, or a chore minted from a merged revision, takes `high` when its source was `critical`. Revisions, however, unblock the parent's PR and therefore inherit their chain root's current priority (including `critical` and its provenance) across all creation paths (human/coordinator `boss task create-revision`, PR review findings, CI failures, and merge conflicts) unless an explicit `--priority` overrides it. An explicit `--priority critical` on `create-revision` still requires a human caller. When a chain root's priority changes while revisions are still open (`todo`, `active`, `blocked`, or `in_review`, non-deleted), those open revisions follow the parent's new priority; terminal (`done`, `archived`) and soft-deleted revisions keep their historical priority.

Provenance of the raise is recorded on the row as `critical_set_by` (the tier, `human`) and `critical_set_at`, both visible in `boss task show --json`, and both cleared when the row is lowered.

## Coordinator requests with human confirmation

The coordinator can submit one batch with `boss task request-critical <ids...> --ask '<verbatim human ask>'` (also available under `boss chore`). When nobody has asked, but a fix is for breakage that stops most work, a coordinator files it as `high` and suggests `critical` with `--reason '<what is broken, since when, what it affects>'` instead. Exactly one of `--ask` and `--reason` is required. This does not change priority, and declining or ignoring the request leaves it as it was. The app shows the quoted ask, or says that the coordinator is suggesting this and gives its reason, with item names and canonical IDs, and Confirm critical / Deny buttons in the chrome above the coordinator pane. Requests expire after five minutes; at most five batches of fifty items may be pending. Changing an item's priority after submission invalidates confirmation of the entire batch.

Only a coordinator can submit; the background coordinator may send only the `--reason` form, during an active event. Only the exact pinned app process can list or resolve requests. Workers and progression sessions are denied independently of the worker-tier feature flag. Coordinator and worker callers cannot register themselves as the app during an app restart. No CLI flag or quoted prompt grants authority. A confirmation atomically records the human actor, confirmation time, verbatim ask or the coordinator's reason (`suggested` says which), and each affected item with its previous priority in `critical_requests` / `critical_request_changes`. This history survives lowering priority. Replays, expired requests, and forged IDs are refused.

Hook prompts were rejected as an authorization source: `UserPromptSubmit` has session and prompt data but no verified human-origin field, and engine-injected pane input also produces that event. App confirmation supplies the human gesture instead. Pending requests are polled every five seconds, including after reconnect; no attention item is created.

The `coordinator_critical_suggestions` flag (on by default) controls `--reason` and also decides whether the background coordinator may set `high` priority on create and update. Off, only the owner's verbatim ask from the interactive coordinator is accepted, and background `high` priority is refused. The iPhone app has no critical-priority confirmation; confirm in the Mac app.

## Surfaces

- `boss task create|update --priority critical`, `boss chore create|update --priority critical`, `boss investigation create --priority critical`.
- The app's priority picker (card popover and edit sheet) offers **Critical**; kanban cards show a solid red `CRIT` capsule, distinct from the tinted `H` chip for `high`.
- `boss task list|show` print the level; `--json` includes `critical_set_by` / `critical_set_at`.
- `bossctl dispatch stats` marks a still-blocked critical row with `CRITICAL` (such a row is waiting on pool capacity itself, not on the cap or a pause); `bossctl dispatch state` declares the bypass alongside the others.
- Dispatch events carry `"critical": true` on the row's `request_recorded` and `worker_claimed`/`skipped` records, and the admission is recorded as `critical`.

## Where it lives

- Write rule and provenance: `tools/boss/engine/work-db/src/critical_priority.rs`; create/update entry points in `insert_helpers.rs`, `create_entities.rs`, `updates.rs`; the worker-pane refusal in `app/work_items.rs` (`resolve_write_actor`).
- Ordering: `WorkDb::list_ready_executions` (`tools/boss/engine/work-db/src/executions_runs.rs`).
- Cap and pause gates: `drain_ready_queue` in `coordinator/scheduler.rs`; the chokepoint arm `DispatchAdmission::Critical` in `coordinator/config.rs`.
