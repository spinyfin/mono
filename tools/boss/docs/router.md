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

`snapshot_json` is cleared after 30 days. The other columns live as long as the execution. Use the commands below to read them without accessing the database.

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

## Inspecting decisions from the CLI

All three commands support `--json` and read engine-owned state without probing providers or changing routing:

```sh
boss route decisions --since 24h
boss route decisions --since 7d --class revision_ci --group-by driver,basis
boss route decisions --since 24h --group-by class,mode --json
boss route explain exec_example
boss route state --json
```

`decisions` lists newest rows first. Exact-match filters are `--driver` (the router's chosen driver), `--class` (also `--work-class`), `--band`, `--basis`, `--mode`, `--trial-key` and `--launch-outcome`; filters combine with AND. `--since` and `--until` are inclusive decision-time bounds accepting RFC3339, a UTC date (midnight), or a duration ago such as `24h` or `7d`. To include an entire day, use a timestamp ending at `23:59:59Z` for `--until`.

`--group-by` accepts `class`, `driver`, `basis` and `mode`, including comma-separated combinations. Grouping by class exposes demand from review, revision and other router work classes. Counts represent **decision rows**, not unique executions or launches: one execution can have several decisions. The default limit is 200 rows for a list and 10,000 for grouping; `--limit` accepts 1–10,000. Groups cover only the returned newest rows. At the limit, text warns and JSON sets `possibly_truncated: true`; narrow the time range before treating counts as complete. A missing chosen driver is `(unset)` in text and `null` in JSON. JSON includes `returned`, `limit`, `group_by`, `groups` and `decisions` (empty when grouped).

`explain` takes an execution id from the list and shows its full recorded history, oldest first. Read one decision in this order:

1. Check the mode and policy digest. A `shadow` choice is a recommendation, not the driver that launched.
2. Read the work class, band, tier, saved signals, routing overrides and overlays. These are the inputs recorded for that decision.
3. Read the chosen driver/model/effort and basis. For example, `weighted` means weighted selection among eligible candidates; `wait` means no candidate could be selected now.
4. Read every candidate's verdict, reason, weight and capacity details. A rejected candidate might report a provider cooldown; an admissible candidate was eligible but not selected. The saved weighted selection identifies its group and selection point.
5. Compare the legacy driver and launch outcome with the recommendation. If waiting, check the reason and next eligible epoch time.

After snapshot retention clears the inputs and candidates, `explain` still prints the durable decision and explicitly reports the missing snapshot. Malformed or unrecognized snapshots are also reported, without inventing reasons. JSON preserves each stored row and adds the parsed `snapshot` and `snapshot_status` (`available`, `unavailable` or `invalid`).

`state` shows the current policy digest, driver enablement, health and holds, concurrency occupancy, running workers, effective capacity bands, sustainable workers, allowance windows and burn sources. Sustainable capacity is in thousandths of a worker; window usage is in basis points, and credit fields are in thousandths of a credit. Unknown values remain explicit. Single-driver classes describe policy fit regardless of temporary health or capacity. State is a current observation, not a reconstruction of the fleet at the time of an old decision.
