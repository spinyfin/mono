# CI repair outcomes

Durable measurements of what happened after a CI-fix attempt pushed, independent of `ci_remediations.status`.

`ci_remediations` is a lifecycle ledger: `succeeded` can mean the worker pushed, the poller retired a green head, or a rebase-only run was marked done. Superseding an old attempt as `abandoned` (`superseded_by_resolved_ci`) drops that row from status-based rates. Retrigger and rebase-only attempts mix into the same `succeeded`/`retriggered` buckets. `work_runs.agent_active_ms` is agent-active time, not wall time of the repair, and `work_runs.finished_at` is stamped by `PaneSpawnRunner` right after pane spawn rather than when the worker completes.

`ci_repair_outcomes` records the facts an experiment needs without using those proxies, keyed on the family root (`chain_root(work_item_id)`):

| Field           | Meaning                                                                                                                                                                     |
| --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `attempt_id`    | `ci_remediations.id`. The row is not deleted when the attempt is abandoned or superseded.                                                                                   |
| `work_item_id`  | Family root task ID (normalised through `chain_root`).                                                                                                                      |
| `original_head` | Original failing PR commit SHA (`mq:` queue keys decoded; Trunk attempts use launch-time `work_executions.pr_head_before`, or `NULL` if unknown).                           |
| `repair_head`   | Head SHA the worker pushed. Completions that do not advance past `original_head` / `pr_head_before` are stored with `exclusion = no_push` and omitted from countable rates. |
| `ci_result`     | First terminal PR-head CI result (`success` / `fail`) observed on `repair_head`. Later polls do not overwrite it.                                                           |
| `ci_in_flight`  | The post-fix head has been seen in progress before a terminal result.                                                                                                       |
| `exclusion`     | `retrigger`, `rebase`, or `no_push` when the attempt was not a countable code fix. Countable rates omit these rows.                                                         |
| `bandaid`       | `detected` / `not_detected` / `unavailable`. Unavailable, truncated, or incomplete diffs are never treated as "not a band-aid".                                             |
| `elapsed_ms`    | `(work_executions.finished_at - COALESCE(work_executions.started_at, MIN(work_runs.started_at))) * 1000` (spans resumed runs).                                              |

## Writers

Production paths, not a side-channel gatherer:

1. **Push.** `WorkDb::record_worker_pr_completion` inserts a row when the completing execution is a CI-fix revision (`created_via = ci-fix:<id>`) or a `ci_remediation` execution. A head that advanced beyond `original_head` / `pr_head_before` is a countable repair (`bandaid = unavailable` until a diff is classified). A completion that did not push is stored with `exclusion = no_push`. Polling retains provisional head observations without attributing them to a worker. Terminal execution paths retain no-push attempts too; cancellation binds only an execution-recorded repair head or Stop-confirmed contribution, never a family observation or the root PR head. Any first terminal CI observation already recorded in `ci_head_first_observations` for `(family_root, repair_head)` is attached automatically.
2. **Band-aid fill.** Merge cancellation runs the same classification, and both the declared-delivery route (`run_done_declaration` post-effects) and the Stop-hook route (`finalize_pr_transition` post-effect) run the shared post-effect off the teardown path. That post-effect also classifies a pure rebase (`exclusion = rebase`) from the original and repair heads' three-dot signatures against the live PR base — independent of reviewer-enqueue, parked state, or merge — then classifies band-aid. When `original_head` is an ancestor of `repair_head`, band-aid compares `original_head...repair_head` via `gh api compare` (`[.files[] | {filename, status, patch}]`). When the worker rebased, it compares `base_ref...original_head` against `base_ref...repair_head` and checks the compare between their merge bases for upstream file overlap, then subtracts the PR deltas, inverting removed original additions and removals. Overlapping upstream file edits are `unavailable`. Any fetch/parse error, truncation (>= 300 files), or missing per-file `patch` leaves `unavailable` without overwriting an existing measured value.
3. **CI observation.** `WorkDb::update_task_pr_poll_state` (the merge poller's green/red/in-flight write) passes the raw PR-head rollup (`raw_pr_head_ci_state`, before any synthetic `merge_queue_rebounce` fail override) into `ci_repair_outcomes::observe_ci`. Observations are recorded only for families that have a `ci_remediations` row. First-write-wins rows in `ci_head_first_observations` are keyed by `(family_root, head_sha)` and attach to matching `ci_repair_outcomes`; polls never bind a live execution to that head. Observations whose outcome already has a terminal `ci_result` are pruned, and cleanup is scoped to the current root, no-push terminal families are pruned, and unattached observations expire after seven days.
4. **Exclusions.** `mark_ci_remediation_retriggered`, `mark_ci_remediation_succeeded_via_rebase`, the shared band-aid/rebase post-effect (`exclusion = rebase` for green and red CI, independent of remediation status and reviewer-enqueue), and no-push completions set `exclusion` so those attempts stay out of green and band-aid denominators.

## Aggregation for experiment arms

`WorkDb::ci_repair_outcome_totals_for_roots` returns measured counts per family root (normalising inputs through `chain_root`). The consumer groups those roots by arm. It does not estimate missing results:

- Next-CI green rate denominator = `next_ci_green + next_ci_red`. `next_ci_unobserved` is reported separately.
- Band-aid rate denominator = `bandaid_detected + bandaid_not_detected`. `bandaid_unavailable` is reported separately.
- Elapsed samples are the countable rows that have `elapsed_ms`.
- `countable` is attempts with `exclusion IS NULL`. Retrigger, rebase, and no-push counts are separate.

Do not read `ci_remediations.status IN ('succeeded','failed','retriggered')` as the next-CI result, and do not use `agent_active_ms` or `work_runs.finished_at` as wall time.

## Integration with a detailed-brief experiment

A later change that compares CI-fix prompt arms should call `ci_repair_outcome_totals_for_roots` (and `list_ci_repair_outcomes_for_work_item` when it needs per-attempt rows). It should not add a parallel detector, a status-based proxy, or experiment-only CLI columns in this table. The detector lives in `boss_ci_log_reader::bandaid` so work-db stays free of log-reader and GitHub compare clients.
