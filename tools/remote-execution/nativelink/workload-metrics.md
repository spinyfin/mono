# NativeLink workload accounting

The hub's workload-metrics instrumentation in the `spinyfin/nativelink` fork
(see the [fork ledger](https://github.com/spinyfin/nativelink/blob/v1.8.6-spinyfin/SPINYFIN_PATCHES.md),
formerly `workload-metrics.patch`) records scheduler events through the existing
NativeLink OTel meter and collector. Prometheus's existing `nativelink` job
scrapes them on port 8889; the worker-slots exporter on 9108 still provides live
capacity and occupancy. No additional polling, journal parsing, CAS reads, or
worker binary change is needed.

## Existing metric inventory and counting correction

The pinned NativeLink source is `37f3b206a8e6d55613abae2b18a0665fff24e096`.
Names below are the Prometheus names after the hub collector's translation.
Definitions are in `nativelink-util/src/metrics.rs`; producers are the scheduler
state manager, in-memory action database, matching pass, and worker service.

| Metric family                                                                                                         | Meaning and previous limitation                                                                                                                                                                                                                                                                                                                                                                   |
| --------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nativelink_execution_completed_count_total`                                                                          | Terminal scheduler operations by result. Previously both `MemoryAwaitedActionDb::update_awaited_action` and `SimpleSchedulerStateManager` incremented it. The database added an unbounded `execution_action_digest`; the manager added instance, priority and worker registration. Summing both double-counted operations until OTel's 2,000-attribute-set overflow distorted the series further. |
| `nativelink_execution_stage_transitions_total`                                                                        | Scheduler state transitions. The database also emitted an extra transition without a stage label. That duplicate producer is removed. Existing worker throughput panels retain the manager's labelled series.                                                                                                                                                                                     |
| `nativelink_execution_active_count`                                                                                   | In-memory database stage occupancy. Retained for existing stage panels; it does not distinguish platforms.                                                                                                                                                                                                                                                                                        |
| `nativelink_execution_queue_time_seconds_*`                                                                           | Completed results' queued-to-worker-start timestamps, grouped by instance/priority/worker registration. Preserved for the worker latency panel. It samples only results with valid timestamps and can include earlier retry time. The new dispatch histogram replaces it in the overview queue panel.                                                                                             |
| `nativelink_execution_total_duration_seconds_*`                                                                       | Completed results' queued-to-worker-completed timestamps. End-to-end latency, not slot occupancy.                                                                                                                                                                                                                                                                                                 |
| `nativelink_execution_stage_duration_seconds_*`                                                                       | Result timestamps for input fetch, command execution and output upload, with `execution_stage` indicating the phase. Preserved.                                                                                                                                                                                                                                                                   |
| `nativelink_execution_cpu_time_seconds_*`, `nativelink_execution_peak_memory_bytes_*`                                 | Worker resource samples by mnemonic/outcome. CPU seconds are distinct from elapsed slot seconds; samples may be missing. Preserved.                                                                                                                                                                                                                                                               |
| `nativelink_execution_output_size_bytes_*`                                                                            | Output file/stdout/stderr bytes in completed results. Preserved.                                                                                                                                                                                                                                                                                                                                  |
| `nativelink_execution_retry_count_total`                                                                              | State-manager retry decisions, not completed operations. Preserved.                                                                                                                                                                                                                                                                                                                               |
| `nativelink_scheduler_queue_depth`, `nativelink_scheduler_queue_oldest_age_seconds`, `nativelink_scheduler_queue_age` | Latest matching-pass queue snapshot, originally mixed across pools. Preserved for compatibility; hub queue panels use the new platform snapshots.                                                                                                                                                                                                                                                 |
| `nativelink_scheduler_executing_oldest_age_seconds`, `nativelink_scheduler_unsatisfiable_queued`                      | Scheduler-wide executing age and unsatisfiable backlog. Preserved and still explicitly scheduler-wide.                                                                                                                                                                                                                                                                                            |
| `nativelink_rpc_server_duration_seconds_*`                                                                            | RPC timing/counts. `GetActionResult` status 0/5 counts successful cache lookups/misses, including repeated requests. Existing cache panels remain available.                                                                                                                                                                                                                                      |
| `nativelink_pool_worker_slots`, `nativelink_pool_worker_running_actions`                                              | Admin API capacity and current occupancy by host/OS. These remain the source for instantaneous saturation.                                                                                                                                                                                                                                                                                        |

The completion counter now has one producer, after successful state persistence,
including abandoned-client terminal transitions. A repeated terminal update or
multiple clients sharing one action do not increment it again. Only `platform`
(`macos`, `linux`, `unknown`) and `execution_result` (`success`, `failure`,
`cache_hit`) remain: at most **9 attribute sets**. An error result with exit code
zero is a failure. This is a metric semantic change: historical data from before
deployment is not repaired. The duplicate producers explain a mechanism for the
reported over-count, but this change does not claim to reconstruct the historical
burst without the original logs and OTel exports.

Per-store hit and miss rates for the small CAS, large CAS and action cache are
a separate set of counters, described in
[store lookups](https://github.com/spinyfin/mono/blob/c619f0c9fc91f8f4e1d127b497b7b50202c1a2ef/tools/remote-execution/nativelink/patches/store-lookups.md). The cache responses counted here are
not a hit ratio.

## New metrics

Each definition in the Rust patch has an OTel description, carried to metric
HELP text, and the corresponding Grafana panels describe its semantics.

| Prometheus metric                                                     | Type and meaning                                                                                                                                                                                                                               | Labels / upper bound per hub process               |
| --------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- |
| `nativelink_workload_queue_depth`                                     | Gauge: queued records observed in the most recent matching pass. Includes unsatisfiable actions and may include actions dispatched during that pass. Empty pools emit zero.                                                                    | `platform`: 3                                      |
| `nativelink_workload_queue_oldest_age_seconds`                        | Gauge: oldest queued action's age since initial submission at that pass, including requeues. Empty pools emit zero.                                                                                                                            | `platform`: 3                                      |
| `nativelink_workload_queue_wait_seconds_{bucket,sum,count}`           | Histogram: time from entering Queued to committing Executing, once per dispatch attempt. A retry starts a new interval. No sample for cache hits or an action cancelled while queued; failed dispatches can have a wait sample.                | `platform`: 3 attribute sets, 60 Prometheus series |
| `nativelink_workload_<dimension>_slot_seconds_total`                  | Counter: elapsed dispatch-to-release seconds, summed once for each occupied scheduler slot. Includes input staging, command, output upload, failed/retried attempts, declined dispatch reservations, and reservations released on worker loss. | `platform`, `group`; limits below                  |
| `nativelink_workload_<dimension>_actions_total`                       | Counter: `executed` counts released slot reservations; `cache_hit` counts successful remote `GetActionResult` responses. A request repeated by a client counts again; these are workload events, not distinct action digests or targets.       | `platform`, `group`, `outcome` (2); limits below   |
| `nativelink_workload_<dimension>_duration_seconds_{bucket,sum,count}` | Histogram: each released reservation's dispatch-to-release elapsed seconds. Same samples as the slot counter; excludes queue and cache hits.                                                                                                   | `platform`, `group`; limits below                  |

Slot time uses the hub's monotonic clock and the lifetime of its occupied worker
ledger entry. A failed dispatch send creates no entry. A completion, retry,
eviction, or disconnect drops one reservation exactly once. A worker lost to the
network can still be physically running: the figure measures scheduler-reserved
capacity, not independently verified CPU execution. Time is charged **at slot
release**, so long active actions appear when released, and a hub crash loses
their unfinished samples. Rates can spike at a batch of releases; compare with
live occupancy for current saturation. Counters restart with the hub; Grafana
uses `rate`/`increase` to handle resets.

Histogram finite boundaries, in seconds, are 0.001, 0.01, 0.1, 0.5, 1, 2, 5, 10,
30, 60, 120, 180, 240, 300, 600, 1800 and 3600, plus `+Inf`. Quantiles are bucket
interpolations. A quiet pool has no duration quantile; it does not have zero
latency. Durations above the final finite bucket cannot resolve their tail.

## Bounded attribution

The four dimensions are **separate metric families**. Do not add their values
together: each is a different projection of the same events, not additional work.

| Dimension | `group` meaning                                                                                                    | Maximum named groups + fallbacks | Maximum sets: slot/duration; actions |
| --------- | ------------------------------------------------------------------------------------------------------------------ | -------------------------------- | ------------------------------------ |
| `action`  | Finite classification of REAPI `action_mnemonic`: compile, link, test, codesign, archive, generate, other, unknown | Conservative cap 8 + 2           | 30; 60                               |
| `package` | REAPI `target_id` before the final `:` (retains repository prefix)                                                 | First 128 + other/unknown        | 390; 780                             |
| `target`  | REAPI `target_id`, without shard or invocation identity                                                            | First 256 + other/unknown        | 774; 1548                            |
| `source`  | CI pipeline/step, worker PR builds, or developer machine                                                           | First 64 + other/unknown         | 198; 396                             |

Only executed slot reservations admit package, target and source names. A cache
hit consumes no slot time, so it only looks up names already admitted by
executed work and is otherwise counted under `other`; a cache-heavy build
therefore cannot use up the admission limits before the expensive consumers
run. The ten action types are a finite set and always admit. The `unknown` and
`other` fallback values never occupy a named slot.

An admitted value is never evicted or renamed during a hub process: doing so
would leave its old cumulative OTel series alive and eventually exceed 2,000
sets. Further values go to `other`; missing, non-ASCII, control-containing or
overlong metadata goes to `unknown`. Values are limited to 256 bytes (source
tags to 160). These limits are below the SDK's cap **per instrument**, even
including cache/execution outcomes. They bound the new workload families to at
most **32,082 Prometheus series** including histogram buckets; the completion
counter adds 9. Retained history across hub restarts can contain older admitted
names until Prometheus retention expires.

The top-N panels rank admitted groups over the selected dashboard time range, skipping groups with no activity in it.
Their `other` row combines admission overflow and the named groups outside the
top N; totals remain complete, but targets already folded into `other` cannot be
individually ranked. This is exact aggregation with a stated coverage limit,
not an approximate heavy-hitter algorithm. A large `other` row signals that a
more selective source taxonomy or a separately reviewed cap change is needed.

Bazel reports the `test-setup.sh` wrapper, the test body and the separate
XML-generation spawn under the one mnemonic `TestRunner`, so all three are
`test`: XML-generation spawns add to test action counts and lower test duration
percentiles. REAPI metadata alone cannot separate them, or split elapsed time
inside a single action. `codesign` covers the rules_apple signing mnemonics
`SignBinary`, `ProcessAndSign`, `BundleTreeApp` (whose time also includes
bundling) and `GenerateCodesigningDossier`. `CppLinkstampCompile` is a compile.
Rust compiler invocations that also link remain compile actions unless their
mnemonic identifies linking.

### First samples of new series

Prometheus `increase` and `rate` cannot see the value a series is born with. The
hub therefore exports a reservation's slot-second and executed-action counters
at zero when it admits it. That does not cover a reservation shorter than the
export interval, histograms, or the first cache hit, so the top-consumer panels
also add the first value of any series with no sample in the hour before the
window. A scrape outage longer than an hour that covers the window start would
count a series' whole total again; an identical series that restarts with the
hub within that hour, and by its first sample has already reached its old value,
loses that value.

## Client identity

The repository's Bazelisk `tools/bazel` entrypoint calls `client_metadata.py`.
Build/test/run/coverage commands receive a prefixed `--build_request_id`:
`nl/v1/<client-platform>/<source>/<fresh-UUID>`. Bazel forwards this as
`RequestMetadata.correlated_invocations_id`, alongside its unchanged
`tool_invocation_id`, mnemonic, and target. Neither UUID becomes a metric label.
The prefix is telemetry only and changes no Action or Command digest.

Source groups are `ci:<pipeline-slug>:<step-key>` for Buildkite,
`worker-pr` when `BOSS_RUN_ID` identifies a managed worker, and
`developer:<short-hostname>` otherwise. Missing CI fields become `unknown`.
No job number, branch, PR number, work-item id, or worker run id is transmitted.
Explicit request ids and `BAZEL_BUILD_REQUEST_ID` are preserved, so clients with
their own correlation convention can remain unattributed. Queries and other
non-build commands pass through unchanged.

Execution platform comes from the action's routed `OSFamily`, after the hub's
existing macOS default. Cache lookups carry no Action platform, so they use the
client platform in the tag; cross-platform clients should supply an appropriate
tag explicitly. Old checkouts, direct calls to a downloaded Bazel binary,
Bazelisk with its wrapper disabled, and other REAPI clients report source
`unknown` until tagged. Never infer identity from a random invocation UUID or
from the worker recorded in an old cached result.

The wrapper mechanism is documented by
[Bazelisk](https://github.com/bazelbuild/bazelisk#toolsbazel), and metadata fields
by the [REAPI schema](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto).

## Dashboards and rollout

Overview retains its panels and separates queue depth, wait p50/p90/p99/mean,
oldest queue age, completion rate and estimated drain time by platform. Workers
retains capacity, throughput, phase timing, faults and host health, and adds four
panels controlled by **Workload platform**, **Workload breakdown**, and **Top
consumers**. Select `target` to find expensive tests/targets or `source` to compare
CI steps, worker PR builds and developer machines. The dashboard time picker is
the accounting window for totals and duration quantiles.

The existing main-branch Grafana publisher installs the dashboard changes.
**New metrics remain inactive until the repo owner approves the normal NativeLink
hub release gate** containing the `workload-metrics` version marker. Only that
gate deploys/restarts the hub; merging this PR does not restart it. Existing
capacity and non-replaced panels keep working while the hub upgrade is pending.
The queue and completion panels fall back to the previous hub-wide queries until
the upgraded hub serves the new series, and again after a hub rollback. The four
workload panels are new and stay empty until the upgrade. The client wrapper becomes
active for new Bazelisk invocations in updated checkouts. No production service
is modified by local validation.

Rollback uses the existing hub release rollback; the fallbacks make a dashboard
revert optional.
The change only observes scheduler lifetimes and emits metrics; it introduces
no scheduling policy, background service, database migration, or runtime flag.
