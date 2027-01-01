# Router: shadow routing

The router chooses a driver, model and effort for a launch, or says why the launch should wait. Today it runs in **shadow** only: its choice is recorded beside the legacy driver decision and changes no launch. The full design is in [the router design doc](designs/router-automatic-driver-model-and-effort-allocation-for-all-work.md).

## Turning it off

`router_shadow` is a kill switch and is on by default.

```sh
bossctl flags set router_shadow false   # stop recording shadow decisions
bossctl flags set router_shadow true    # start again
```

It is read live; no restart is needed. While it is off, no new decisions are recorded. A launch outcome can still be written to a decision recorded earlier.

## When a decision is recorded

```mermaid
flowchart LR
    A[Execution inserted] --> M[Legacy path marks the execution]
    B[Launch admission] --> M
    M --> W[router-shadow thread]
    W --> P[Routing policy]
    P --> R[(route_decisions, mode shadow)]
```

- At insert and at launch admission, for every execution kind, including answer agent and review kinds.
- A row is added only when the router's choice, the legacy driver, the legacy reason or the legacy exclusions change, or after a launch outcome was recorded, so re-checking a waiting row adds nothing.
- The legacy path only sends a mark, so a slow or faulty policy cannot change or hold up the decision being made. A separate thread then reads the committed state and runs the policy. It shares the database connection, so other database work can wait while it reads and writes; it reuses one read of the fleet state for five seconds.
- A decision reflects the state when that thread evaluates it, not when the mark was made. If the thread is behind, the decision for an insert can already see the admission-time legacy state, and the insert-time comparison is not recorded separately.
- The execution being decided is left out of the live and concurrency counts, so a claimed row can fill the slot it already holds.

## What a row holds

Each row in the `route_decisions` table of the engine database has the router's work class, band, tier, basis, chosen driver, model and effort (or the wait reason and next eligible time), the policy digest and `legacy_driver`.

`snapshot_json` holds two objects:

- `decision`: the router's full decision, including every candidate and why it was rejected.
- `legacy`: the legacy `driver`, its `reason` (for example `trial`, `allocation_overflow` for Kiro or Bedrock concurrency, or `capability`) and `split_at_decision`, the split in force, whose `exclusions` name host-capability skips and whose `trial_key` and `trial_arm` name any trial.

`legacy.driver` is null when the legacy path is waiting or refused. An execution the legacy path records nothing for, such as an answer agent, reports reason `default` and the driver it launches on: for an answer agent, the default driver of the product that owns the document, else the engine default. The router gets that product and its defaults too.

`snapshot_json` is cleared after 30 days. The other columns live as long as the execution. No command reads these rows yet.

## Launch outcome

The latest decision for an execution gets `started` when its worker starts, or `failed_before_brief` when the launch fails before the worker receives its brief. A recorded start failure replaces an earlier `started`; otherwise the first outcome stands. A launch that is cancelled or deferred records no outcome.

## Router flags in storage

Storage has no flag store, so the engine app pushes one snapshot of every router flag into it, at startup and after each change. A router flag is one named `router`, `router_*` or `route_*`; a new flag with such a name needs no other plumbing.

## Per-driver routing switches

`route_driver_<driver>` is the owner's off control for a driver. There are seven:
`route_driver_claude`, `route_driver_codex`, `route_driver_grok`,
`route_driver_agy`, `route_driver_agy_3p`, `route_driver_kiro` and
`route_driver_bedrock`. On means the driver is a routed candidate for the
classes it is qualified for. Off means it is never automatically routed. An
owner pin, or an enabled trial whose candidate it is, can still reach it,
subject to its capabilities and allowances. While routing is shadow-only,
these switches affect shadow decisions only; legacy allocation continues to
use the traffic split.

A switch the owner has not set is derived from the stored split at read time:
a positive share is on and a zero share is off. An explicit setting wins over
the split and is never rewritten, with one exception to its effect:
`bedrock_traffic_allocation` gates Bedrock, so while that flag is off Bedrock
is excluded even with a positive share or an explicit on. The saved setting is
kept, and an owner pin still reaches Bedrock. The flag listing shows the value
in force. Unset switches are not persisted as owner settings, so later
traffic-split edits during calibration remain visible; first enable commits
them. No periodic health or quota update writes a switch.

## When something goes wrong

A router error or panic is logged as a warning starting `router shadow failed`, with the execution id, and no row is written for that attempt. The legacy decision is unaffected.

## Known limits

- Declared experiment route effects are not applied, so a shadow choice can differ from what an experiment arm would require, and shadow routing enrols no family in an experiment.
- The policy's parameters are starting values that have not been calibrated.
