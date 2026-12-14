# Per-driver duration: execution elapsed time is the experiment guardrail; active time is a separate measure

- Updated: 2026-12-14
- Status: implemented in CLI and app; production coverage and physical sleep acceptance remain unverified
- Source baseline: `63eccd292024` on `main`
- Review evidence: merged PR descriptions and diffs, checked against current source; no production database access or new runtime measurements
- Related designs: [host suspension](host-suspension-engine-side-sleep-awareness-and-clocks-that-do-not-count-suspended-time.md), [Token Usage window](token-usage-window.md)
- Operational references: [host timing](../host-timing.md), [token experiments](../token-experiments.md)

Execution elapsed time, rather than summed agent turn time, is the primary duration guardrail for `blocking_waits`. Boss now exposes both measures in the CLI and Token Usage window, with separate coverage and uncertainty; engine downtime remains a diagnostic adjustment because detached workers can continue working.

## Verdict

The capture, persistence, projection, experiment reporting and app consumers have shipped. The original four capabilities became nine merged changes, including the independent active-time repair. Their integration supports per-driver duration comparisons, but neither the historical “92% missing” rate nor physical sleep correction has received the final operational acceptance measurement. Full measured coverage is not established by the merged code or its tests.

## Goals and boundaries

- Report active and execution wall duration by recorded driver, pipeline stage, execution kind and experiment arm, with mean, median, p90 and explicit denominators.
- Make the `blocking_waits` duration, stale-worker reap and expired-wait guardrails computable within driver and arm.
- Preserve missing, partial, unsupported, invalid and censored measurements instead of treating them as zero.
- Persist suspension and engine availability evidence across restarts without rewriting historical execution timestamps.
- Account for every eligible execution with either a measurement or a reason it cannot be measured. This means accounting coverage, not a promise to reconstruct unavailable provider records or pre-instrumentation history.

This reporting work does not redefine worker timeout/reap policy, enable experiments, or make active time equivalent to CPU, inference, billing or elapsed time. Human, network, quota and CI waits after first start remain in wall duration. Time to merge/ready remains a separate family outcome. Remote executions require matching host evidence; local sleep is not a correction for another host.

## Findings and evidence limits

The original baseline (`61459687`, 2026-12-03) reported `4339 / 4716` measured runs lacking `agent_active_ms`. That supplied observation included intentionally unsupported drivers and unknown Claude/Codex omissions; it was not reproduced during this review.

[PR #4268](https://github.com/spinyfin/mono/pull/4268) established concrete capture failures using Claude Code 2.1.336 and Codex CLI 0.169.0: interrupted Codex turns emitted previously ignored `turn_aborted.duration_ms`; Claude modes/interruption paths could omit native duration records; and completion from inside a tool call could destroy a pane before its final record flushed. Normal completion formats were still recognized. These observations explain failure mechanisms, not the proportion of historical gaps attributable to each mechanism.

The old aggregate folded missing active values as zero. The repair made `CostMeasurement.agent_active_ms` nullable and added `runs_with_active_time`, independent of token coverage. Later completeness storage established a second distinction: presence of an active sum does not prove that all turns were captured. Historical sums without that evidence remain partial.

The original design found no recorded decision about excluding engine downtime from experiment duration. It explicitly chose diagnostic-only exclusion; the implementation follows that choice. No missing rationale is presumed to have existed.

The review also checked subsequent [PR #4832](https://github.com/spinyfin/mono/pull/4832), because current source no longer has the large-ledger omission described in #4652. The status of that limitation is resolved, not outstanding work.

## Alternatives and durable decisions

### Active time as the sole duration guardrail

Rejected because ending turns during waits reduces active time by construction even if execution completion gets slower. Active remains useful for workload, as the existing summed Active column demonstrates. Equal execution boundaries imply equal raw-wall guardrails despite different turn segmentation; they do not imply equal active sums.

### Raw wall time as the only duration measure

Raw wall shipped first and remains the primary guardrail, preserving an auditable baseline. It cannot meet the sleep-corrected goal alone: a suspended local host cannot make execution progress. Corrected figures therefore accompany raw wall rather than replacing it silently.

### Treat every heartbeat gap as sleep or engine downtime

Rejected as a point estimate. Scheduler delay, persistence failure, engine failure and host suspension can all create gaps, while detached workers can continue through engine failure. Existing wall timestamps remain valid event labels; they do not establish the cause or precise location of a gap.

### Use IOKit notifications as the sole clock authority

Not selected: notifications cannot recover events missed while the engine is stopped and require a power-notification lifecycle. The implementation reuses paired clocks already used by the spoke, with a shared leaf crate. Validation checks that chosen mechanism; it is not a comparative study proving it better than every alternative. Physical sleep acceptance remains outstanding, and failure there would require revisiting the detector rather than declaring correction accepted.

## Metric contract and invariants

The protocol lives in `tools/boss/protocol/src/types/usage_report.rs` and `experiment_duration.rs`; shared classification and quantiles live in `engine/usage-report/src/duration.rs`.

| Report field / metric             | Sample and definition                                                         | Conditions and caveats                                                                                                                                                                              |
| --------------------------------- | ----------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `CostMeasurement.agent_active_ms` | Nullable sum of measured run active values, with `runs_with_active_time`.     | Provider native durations take precedence over emitted-boundary fallbacks. Presence is not completeness. Explicit measured zero stays zero.                                                         |
| `complete_active`                 | Sum of all recovered runs once per terminal, started execution.               | Every run must have reconciled, complete turn evidence. Incomplete sums enter `partial_sum_ms`, never complete-sample quantiles. Parent and nested workloads are summed, so active may exceed wall. |
| `sleep_clean_active`              | Complete-active executions whose contributing turns are proven sleep-clean.   | Raw provider totals are unchanged. Confirmed overlap is excluded; unknown overlap is not clean.                                                                                                     |
| `wall` / `raw_wall`               | `1000 * (finished_at - started_at)` for terminal, started executions.         | Includes sleep, engine outages and intervening waits. Stored execution timestamps have second precision. Invalid/reversed timestamps do not become zero.                                            |
| `wall_excl_host_sleep`            | Raw wall minus bounded host-suspension overlap.                               | Only fully covered, continuous evidence with bound width at most 1,000 ms contributes a point sample.                                                                                               |
| `wall_excl_sleep_and_engine_down` | Raw wall minus the union of sleep and confirmed engine-unavailable intervals. | Diagnostic only. Uncertain crash intervals retain bounds and withhold a point value.                                                                                                                |
| `censored_age`                    | Age of each started, non-terminal execution at the report's `as_of_epoch_s`.  | Separate from completed-duration quantiles; running executions remain visible even when their ages are invalid.                                                                                     |

These are query-time report projections, not new mutable duration columns on `work_executions`. Per-execution `ExecutionDurationTimingRow` exposes raw `execution_wall_ms`, correction quality/bounds, covered and uncovered milliseconds, resolution, engine-unavailable bounds and active-timing evidence.

For raw wall, corrected wall and complete active:

`measured + missing + partial + unsupported + invalid == eligible`

For sleep-clean active, add `excluded` to the left side. Eligible means terminal and started. Started non-terminal executions are `censored`; terminal unstarted executions are `never_started`; non-terminal unstarted executions are `pending`. All three sit outside the completed denominator. For censored-age statistics only, eligible and censored both denote the running population, with measured plus invalid equalling eligible. Caveats are orthogonal counts.

No measured samples means absent/null mean, median and p90, not zero. Median averages the middle pair; p90 is nearest rank `ceil(0.9*n)`. Outcome breakdowns retain failed, cancelled, orphaned/reaped and never-started executions alongside successes. A resumed execution spans first start to final finish; a new execution is a new sample.

### Cohorts, windows and grouping

Token and run-active figures retain the run-created-time window. Duration independently selects executions by first start in `[since, until)`, using `created_at` only to account for unstarted rows, then loads their recovered runs. No-token executions still contribute wall time. The duration report labels this basis `execution_first_start` and carries one observation time.

Duration groups are recorded launch driver × pipeline stage × execution kind × experiment arm, independent of the token tree's chosen grouping. Stage uses the existing execution-kind, review-role and task-provenance classifier. The planned run-derived ambiguous-stage bucket was not implemented: stage is an execution classification, so wall time is not duplicated across run models or stages.

Recorded launch-driver attribution is distinct from current-routing inference and from unknown. Inferred driver labels and filter exclusions carry caveats; a driver filter cannot silently treat current routing as historical launch evidence. Model and token-coverage filters return an explanatory unavailable duration section because they cannot define an unambiguous execution cohort.

### Experiment comparisons

[PR #4652](https://github.com/spinyfin/mono/pull/4652) added optional `ExperimentOutcomesReport.outcomes.execution_durations`, separate from `AffectedStageRunStats` and existing family-first-driver `by_driver` outcomes. Its basis is `execution_first_start/family_enrolled_affected_stage/actual_execution_driver`, version `1`. Changing cohort, coverage gates or duration basis requires a new version; correction availability does not silently change the primary metric.

Family enrollment and arm consistency use complete launch history, including launches outside the execution-start window. Selected executions must match the registered affected stage and, where present, the recorded launch-time predicate. Mixed, stopped, unenrolled, not-recorded, unmatched and off-stage cases are explicit exclusions. Missing historical predicate evidence is not a match. A family with no selected-window execution is a family exclusion, not an invented execution.

Each actual-driver/stage/kind/arm cell reuses the duration classifier and carries distinct measured-family counts per metric. Comparisons require at least 15 measured families in each arm and at least 95% measured coverage of started executions; the denominator includes censored executions. This 95% gate is stricter than the original plan, which required the family minimum but allowed deltas despite incomplete coverage. The shipped rule prevents a largely unmeasured or in-flight cohort from producing a comparison; no separate empirical justification for the exact 95% cutoff was recorded in the reviewed PRs.

Comparable cells report treatment-minus-control mean, median and p90, plus relative median change (null for zero control median). The `blocking_waits` +25% median guardrail uses raw execution wall, labelled as including sleep, within a driver/stage/kind cell. It is displayed evidence, not automatic experiment shutdown. [The operator documentation](../token-experiments.md) now names this computed metric.

The initial #4652 implementation omitted key-less family executions and exact off-stage counts at 256 or more family roots to meet existing query budgets. #4832 removed that compromise using partial execution indexes, a covering run index, separate NULL/non-NULL arm queries and deterministic Rust sorting. Key-less root/child and review-guide-owner rows now load at any ledger size; recorded-key off-stage counts are exact. Family lookup includes roots and one generation of children, with chain-root resolution for review-guide attribution. The regression that previously expected missing detail was updated in the same change.

## Capture and durable evidence

### Active capture and completeness

Before reaping verified Claude/Codex panes, #4268 captures the transcript and settles the latest turn, bounded to eight seconds. Claude terminal replies without a trailing native duration get up to one second to drain without interruption. Open turns may receive the driver's existing interrupt gesture; missing transcript files and stale timestamped open turns skip it. Dead panes are read without interruption.

Codex captures both completion and aborted-turn native durations. Claude can pair emitted user-prompt and terminal/interruption timestamps; Codex can pair emitted start/end timestamps when native duration is absent. Distinct Claude duration UUIDs accumulate idempotently. Neither execution wall time nor teardown deadlines substitute for active time. Hard-killed/truncated transcripts without usable boundaries remain unknown.

[PR #4528](https://github.com/spinyfin/mono/pull/4528) added `run_turn_timing_captures` and `run_turn_timings` with migration `20261210_0025_run_turn_timing`. Turn identity is `(run_id, transcript_scope, turn_id)`; source, genuine start/end bounds, open/closed-measured/closed-untimed status and nested provenance are retained. Replay/truncation uses replacement reconciliation, and unavailable delegated transcripts prevent completeness. A native duration without a start timestamp does not manufacture one by subtraction.

A run is complete only when captured turns are closed and timed, their sum reconciles with the recorded active total, and delegated transcripts are available. Uncaptured historical sums remain unproven partial lower bounds. Grok and Antigravity variants without measurements are classified as unsupported. Kiro also skips turn capture, but the duration classifier currently omits it from `active_unsupported`, so its unmeasured executions appear as missing instead; this is an unfinished coverage-classification contract, not evidence of a Kiro capture failure.

Sleep overlap uses each run's recorded host, falling back to execution host only for legacy missing run hosts. `Confirmed`, `Clean` and `Unknown` are separate from completeness. Unknown reasons include absent/invalid bounds, partial brackets, pre-coverage history, gaps, discontinuities, query limits and sum mismatch. Clean classification tolerates less than 1 ms total possible suspension from OS read jitter using nanosecond bounds; ambiguity of at least 1 ms remains unknown. This refinement avoids turning normal microsecond read uncertainty into blanket missing sleep-clean coverage.

### Host clocks and persistence

[PR #4262](https://github.com/spinyfin/mono/pull/4262) introduced `boss-host-suspension`, an injectable synchronous leaf crate reused by the engine and spoke. macOS pairs `CLOCK_MONOTONIC_RAW` with `CLOCK_UPTIME_RAW`; Linux pairs `CLOCK_BOOTTIME` with `CLOCK_MONOTONIC`. Unsupported platforms return unsupported evidence. The shared POSIX reader brackets continuous → awake → epoch → continuous reads and records read uncertainty, host/machine identity, boot identity and units.

The raw macOS pairing avoids mixing NTP-slewed and unslewed counters: #4262 observed a 5.111-second offset after 7.8 days with the mixed pairing. This is a concrete reason for the adapter choice, not a live sleep-transition acceptance result.

[PR #4349](https://github.com/spinyfin/mono/pull/4349) added migration `20261206_0408_host_timing` and the ledger:

| Storage                         | Meaning                                                                                                                                                            |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `engine_host_sessions`          | Process lifetimes ordered by monotonic per-host session sequence; live, orderly shutdown or uncertain exit.                                                        |
| `host_clock_samples`            | Startup, periodic, boundary, shutdown and recovery readings, with optional execution identity. Late observations use `execution_uncertain`, not fabricated starts. |
| `host_suspension_brackets`      | Suspension quantity and uncertainty between samples, or a discontinuity. No invented sleep start/end edges.                                                        |
| `engine_availability_intervals` | Confirmed orderly shutdown-to-start gaps or uncertain crash bounds between consecutive sessions.                                                                   |
| `metadata.host_timing_since`    | Instrumentation start; not proof that every later execution has full coverage.                                                                                     |

The real caller is `engine/app/src/app/server.rs`, not the originally suggested `core/main.rs`, because the server owns startup, RPC shutdown and signals. It samples at startup, every 15 seconds by default, execution boundaries and shutdown. Sampling/persistence are serialized, brackets start at the last durable sample, and a failed write does not advance that anchor. A non-coalescing unbounded event subscription precedes live-execution recovery; shutdown drains it before closing the session and cancelling the task scope. Failed shutdown capture marks an uncertain exit rather than promoting a stale observation.

Boot changes, host mismatches, resets and epoch discontinuities invalidate epoch correction. Same-boot restart brackets can recover suspension quantity without proving a crash time. Bounded indexed reads handle backward wall windows and cap evidence at 10,000 rows; reaching the projection cap withholds correction rather than trusting a truncated scan.

[PR #4477](https://github.com/spinyfin/mono/pull/4477) reads execution boundaries and host-matched evidence in one database snapshot, batching by host and slicing per execution. NULL execution hosts follow the existing `local` convention. Overlap bounds account for bracket placement and epoch skew; complete coverage and at most 1,000 ms bound width permit a point correction, matching second-granularity execution anchors. Engine downtime and sleep are unioned before subtraction.

The aggregate JSON key is `wall_excl_host_sleep`, while the metric enum value and per-execution correction field remain `wall_excl_sleep`. This intentional asymmetry preserves older clients that reserved the old aggregate key but could not decode its new enum value. Compatibility is on the wire-decoding dimension; it does not make old clients capable of displaying the new statistic.

### Guardrail events

[PR #4267](https://github.com/spinyfin/mono/pull/4267) added migration `20261204_1729_execution_guardrails`, durable wait identities/generations, typed event keys and `execution_guardrails_since`. Declaration/renewal and proposal acceptance commit atomically; live holds install only after commit. Renewals and retries do not double-charge waits or duplicate expiry events. Termination settles waits; startup and a 60-second reconcile record overdue expiry with deadline and observation time separately.

Successful stale-reap decisions commit with orphaning and count once per execution. Physical cleanup failures are separate events. Reporting projects these onto the same experiment execution cohort, with `observed` counts including old partial instrumentation and `covered` counts restricted to executions started after instrumentation began.

Rates distinguish reaped executions / instrumented started executions, executions with an expiry / instrumented started executions, and expiry events / declared waits (including still-active waits). Ongoing instrumented executions are explicit. An old execution with no event history is not evidence of zero.

## CLI and app surfaces

`boss cost rows` renders overall and grouped distributions, coverage, outcome breakdowns, censored ages and timing caveats. Per-execution correction diagnostics respect depth: omitted at task depth, limited to ten with an omitted count at default execution depth, and complete at run depth or in JSON. Duration is not added to every other task/window/top cost report.

`boss cost experiment <key>` renders actual-driver/stage/kind/arm duration and guardrail tables. Keyless experiment listings and app roster requests omit `execution_durations`; they do not claim an empty measured cohort.

[PR #4831](https://github.com/spinyfin/mono/pull/4831) consumes the engine objects in the Token Usage window. Breakdown has an expandable, height-bounded Duration panel; its summary pairs wall and active medians with their own coverage. Expanded detail includes group/outcome distributions, full UTC coverage/as-of timestamps, resolution, engine-unavailable bounds and active-timing caveats. The existing summed Active column retains measured-run coverage.

Experiments adds an execution-duration card with actual driver, stage, kind and arm; host coverage, caveats, per-group active timing, guardrail rates and comparable deltas are visible. Loading, failed, pending, older-engine and reported states are distinct. Missing payload means “not reported”; a present payload without measured samples means “no measured samples”; missing quantiles never render as zero. The keyless Sol vs Astra comparison hides this card.

Swift displays server-computed statistics and never averages child medians into a headline. The app work is a consumer of optional objects, not a separate duration computation or new RPC.

## Validation and deployment

This evidence validates the chosen design; it is not an options-selection study. The following results are recorded in the merged PRs, not reruns performed for this document update.

| Boundary           | Recorded evidence and limits                                                                                                                                                                                                                                                                                                                                                 |
| ------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Provider → capture | #4268 ran actual installed CLI modes and checked resulting fixtures. Claude used an isolated loopback model response; this exercised CLI persistence/interruption, not production model latency. Tests cover replay, fallback precedence, idle gaps and teardown settlement.                                                                                                 |
| Clock → ledger     | #4262 observed awake paired-clock stability and isolated startup/tick/shutdown. #4349 exercised real on-disk isolated engine startup, restart, shutdown, write failures and event bursts. No physical sleep cycle was performed.                                                                                                                                             |
| Ledger → report    | #4477 tests use the actual monitor, storage, report builder and wire event with an injected clock. A 100-second execution with 40 seconds sleep and 60 seconds overlapping orderly downtime yields 60 seconds sleep-excluded and 40 seconds after union subtraction; uncertain exit withholds the diagnostic point. #4528 covers capture-to-storage-to-report turn evidence. |
| Experiment cohort  | #4652 tests mixed arms/drivers, affected-stage predicates, missing historical evidence, censored coverage and event denominators. #4832 verifies key-less inclusion and exact off-stage counts at large ledger size. Its 5,000-family RPC used 2,057,000 VM steps for seven days and 9,581,000 all-time, within unchanged 2,400,000 / 9,800,000 budgets.                     |
| Engine → CLI/app   | #4831's `TokenUsageDurationIntegrationTests` starts a real isolated engine, seeds complete/partial/missing measurements and guardrail events, decodes live replies through production app parsers, and compares CLI output for the same cohort. This proves report/transport/decoder parity, not provider capture or physical clock accuracy.                                |
| Rendering          | #4831 registered captures of real SwiftUI views with representative fixtures for coverage, uncertainty and loading/error states. No live interactive GUI connected to an engine was captured; the transport path was exercised headlessly as above.                                                                                                                          |

Additive storage and reporting are live on deploy; experiment flags are not enabled by reporting. Early clock/guardrail PRs had no reporting consumer, but #4477, #4652 and #4831 completed those connections. Historical missing measurements are intentionally not backfilled. The reviewed changes introduce no dedicated runtime activation/kill switch for timing collection or reporting; their interval override is configuration, not a runtime off switch. The PRs record that deployment choice but no general rollback decision for the combined subsystem.

## Remaining acceptance work and limitations

- **Measure production active coverage after deployment.** #4268 explicitly leaves per-driver `boss cost series` coverage remeasurement outstanding. Audit a post-deployment window for Claude/Codex, distinguish missing totals from unproven completeness and unsupported drivers, and investigate residual supported-driver failures. Without that result, the original 92% observation is neither a current rate nor a demonstrated improvement.
- **Complete owner-controlled physical sleep acceptance.** Follow [the host-timing procedure](../host-timing.md) with an isolated real engine through sleep/wake and orderly restart, then reconcile durable samples and reported execution correction within published bounds. Historical suspended time, awake stability and injected clocks cannot supply this evidence. This acceptance gates a claim of validated physical sleep correction; it did not gate the already-merged implementation.
- **Classify unsupported Kiro active time consistently.** `core/src/run_cost.rs::turn_timing_payload` explicitly skips Kiro native timing, but `usage-report/src/duration.rs::active_unsupported` recognizes only Grok and the Antigravity variants. Align the coverage reason across rows, experiments and app consumers, with behavioral regression coverage; do not fabricate timing values.
- **Retain explicit uncertainty.** Long brackets, execution boundaries inside sleep brackets, remote hosts without evidence, query caps, clock discontinuities and pre-ledger history legitimately reduce measured corrected coverage. Complete-active and sleep-clean statistics share the terminal-started denominator but have different measured populations and requirements.
- **Keep operational policy separate.** Engine-down-adjusted duration is diagnostic, completed-only quantiles still need censoring context, and the quarter-increase guardrail remains a displayed comparison. No survival estimator or automatic experiment stop was added.

## Implemented components

| Capability                                | Landed boundary                                                                                                                                                                                            |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Active capture repair and nullable totals | [#4268](https://github.com/spinyfin/mono/pull/4268): capture/parser and teardown settlement; coverage also reached the inspector and work-item cost summary before the final duration UI.                  |
| Raw execution distributions               | [#4309](https://github.com/spinyfin/mono/pull/4309): direct execution window, optional report, coverage/outcomes, CLI.                                                                                     |
| Shared host clocks                        | [#4262](https://github.com/spinyfin/mono/pull/4262): leaf crate, Linux/macOS adapters, spoke reuse and engine caller.                                                                                      |
| Durable guardrails                        | [#4267](https://github.com/spinyfin/mono/pull/4267): transactional waits, stale-reap events and reconciliation.                                                                                            |
| Durable host evidence                     | [#4349](https://github.com/spinyfin/mono/pull/4349): sessions, brackets, availability, boundary capture and restart recovery.                                                                              |
| Corrected duration                        | [#4477](https://github.com/spinyfin/mono/pull/4477): bounded projection, union subtraction and compatible wire keys.                                                                                       |
| Turn completeness and sleep caveats       | [#4528](https://github.com/spinyfin/mono/pull/4528): scoped turn identity, reconciliation, sleep-clean samples.                                                                                            |
| Experiment duration and guardrails        | [#4652](https://github.com/spinyfin/mono/pull/4652): execution cohort, comparison gates and operator documentation; [#4832](https://github.com/spinyfin/mono/pull/4832) completes large-ledger accounting. |
| Token Usage rendering                     | [#4831](https://github.com/spinyfin/mono/pull/4831): Breakdown/Experiments views, compatibility and real-engine CLI/app parity.                                                                            |

The implementation therefore extends the original plan with native interruption recovery, subagent completeness, Linux/spoke clock reuse, explicit pending/excluded coverage states, the 95% comparison gate and indexed large-ledger recovery. The two acceptance items and Kiro coverage correction remain work to complete.
