# CI repair outcomes

Durable measurements of what happened after a CI-fix attempt pushed, independent of `ci_remediations.status`.

`ci_remediations` is a lifecycle ledger: `succeeded` can mean the worker pushed, the poller retired a green head, or a rebase-only run was marked done. Superseding an old attempt as `abandoned` (`superseded_by_resolved_ci`) drops that row from status-based rates. Retrigger and rebase-only attempts mix into the same `succeeded`/`retriggered` buckets. `work_runs.agent_active_ms` is agent-active time, not wall time of the repair.

`ci_repair_outcomes` records the facts an experiment needs without using those proxies:

| Field           | Meaning                                                                                                   |
| --------------- | --------------------------------------------------------------------------------------------------------- |
| `attempt_id`    | `ci_remediations.id`. The row is not deleted when the attempt is abandoned or superseded.                 |
| `original_head` | Head SHA at trigger.                                                                                      |
| `repair_head`   | Head SHA the worker pushed.                                                                               |
| `ci_result`     | First terminal CI result (`success` / `fail`) observed on `repair_head`. Later polls do not overwrite it. |
| `ci_in_flight`  | The post-fix head has been seen in progress before a terminal result.                                     |
| `exclusion`     | `retrigger` or `rebase` when the attempt was not a code fix. Countable rates omit these rows.             |
| `bandaid`       | `detected` / `not_detected` / `unavailable`. Unavailable diffs are not treated as "not a band-aid".       |
| `elapsed_ms`    | `(work_runs.finished_at - work_runs.started_at) * 1000`, distinct from `agent_active_ms`.                 |

## Writers

Production paths, not a side-channel gatherer:

1. **Push.** `WorkDb::record_worker_pr_completion` inserts a row when the completing execution is a CI-fix revision (`created_via = ci-fix:<id>`) or a `ci_remediation` execution, with `bandaid = unavailable` until a diff is classified.
2. **Band-aid fill.** Completion compares `original_head...repair_head` with the existing `gh api compare` jq `[.files[] | {filename, status, patch}]` and calls `boss_ci_log_reader::bandaid::classify_bandaid_from_compare_files_json`. A fetch or parse miss leaves `unavailable`.
3. **CI observation.** `WorkDb::update_task_pr_poll_state` (the merge poller's green/red/in-flight write) stamps in-flight, then the first `success` or `fail` on that `repair_head`.
4. **Exclusions.** `mark_ci_remediation_retriggered` and `mark_ci_remediation_succeeded_via_rebase` set `exclusion` so those attempts stay out of green and band-aid denominators.

## Aggregation for experiment arms

`WorkDb::ci_repair_outcome_totals_for_roots` returns measured counts per family root. The consumer groups those roots by arm. It does not estimate missing results:

- Next-CI green rate denominator = `next_ci_green + next_ci_red`. `next_ci_unobserved` is reported separately.
- Band-aid rate denominator = `bandaid_detected + bandaid_not_detected`. `bandaid_unavailable` is reported separately.
- Elapsed samples are the countable rows that have `elapsed_ms`.
- `countable` is attempts with `exclusion IS NULL`. Retrigger and rebase counts are separate.

Do not read `ci_remediations.status IN ('succeeded','failed','retriggered')` as the next-CI result, and do not use `agent_active_ms` as wall time.

## Integration with a detailed-brief experiment

A later change that compares CI-fix prompt arms should call `ci_repair_outcome_totals_for_roots` (and `list_ci_repair_outcomes_for_work_item` when it needs per-attempt rows). It should not add a parallel detector, a status-based proxy, or experiment-only CLI columns in this table. The detector lives in `boss_ci_log_reader::bandaid` so work-db stays free of log-reader and GitHub compare clients.
