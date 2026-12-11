# Per-driver duration: execution elapsed time is the experiment guardrail; active time is a separate measure

- Date: 2026-12-03
- Status: proposed; design only
- Evidence baseline: `61459687` on `main`; source inspection, plus the supplied seven-day coverage observation
- Related designs: [host suspension](host-suspension-engine-side-sleep-awareness-and-clocks-that-do-not-count-suspended-time.md), [Token Usage window](token-usage-window.md)

Execution elapsed time, rather than summed agent turn time, is the primary duration guardrail for `blocking_waits`. Both measures belong in Boss, with their sample units, coverage and clock limitations visible; engine downtime must not silently be treated as time when a worker could not work.

## Verdict

Keep the four intended capabilities, but split the remaining implementation at the clock, persistence, reporting and UI boundaries. The active-time capture repair is already underway and is an external dependency, not another task in the breakdown. Ship plainly labelled wall duration first; add sleep correction only where there is evidence covering the execution, and keep engine-unavailable time as a separate diagnostic adjustment.

## Goals

- Report active and execution wall duration per recorded driver, pipeline stage, execution kind and experiment arm in `boss cost` and the Token Usage window.
- Provide mean, median and p90 with explicit measured/eligible counts; missing, unsupported and partial measurements must never become zero samples.
- Make the `blocking_waits` duration, stale-worker reap and expired-wait guardrails actually computable within each driver and arm.
- Persist host suspension and engine availability evidence across restarts, exposing corrected durations and uncertainty without rewriting historical timestamps.
- Reach full accounting coverage: every eligible execution has a measured value or a specific reason it cannot be measured. This does not promise recoverable active time for drivers that do not emit it.

## Non-goals

- Change worker timeout, reap, wait or scheduling policy; the host-suspension design owns changes to those policies.
- Equate active time with CPU time, inference latency, billing time or wall duration. Concurrent subagent turns may make summed active time exceed execution elapsed time.
- Redefine time to merge/ready, remove human waits from the primary guardrail, infer sleep from quiet logs, or backfill unsupported durations with zero.
- Add a distributed clock service or claim the engine host's sleep describes a remote worker. Other hosts remain explicitly uncorrected until they supply their own evidence.
- Change an experiment treatment or enable experiments as part of reporting deployment.

## Findings and evidence limits

Source references below are repository-relative and refer to the baseline above. The reported `4339 / 4716` runs missing active time is supplied operational evidence, not a measurement repeated in this design run. No production database was accessed.

| Finding                                                                                            | Source and implication                                                                                                                                                                                                                                                               |
| -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Claude turn durations and Codex completion durations are summed, including subagent contributions. | `tools/boss/engine/core/src/run_cost.rs:201-213,279-285,416-424,482-512,1256-1304`. A duration record's presence alone does not establish completeness of every turn in a run.                                                                                                       |
| Native Grok/Antigravity usage intentionally omits equivalent active time.                          | `tools/boss/engine/core/src/run_cost/native.rs:177-182`. Unsupported coverage must be distinguishable from capture failure.                                                                                                                                                          |
| The aggregate loses missingness.                                                                   | `tools/boss/engine/usage-report/src/fold.rs:136` uses `unwrap_or(0)`; `tools/boss/protocol/src/types/cost_report.rs:68` exposes a non-optional sum without active-specific sample coverage. The existing repair owns this defect and its diagnosis.                                  |
| Execution timestamps already reach usage records.                                                  | `tools/boss/engine/usage-report/src/record.rs:115-116`; `work-db/src/executions_runs.rs:1408` preserves first start. `executions_runs.rs:154-157` explains why pane run finish is spawn-return, not worker finish. Use execution boundaries, never run finish, for elapsed duration. |
| Experiment statistics currently use a different sample unit.                                       | `tools/boss/protocol/src/types/cost_report.rs:412-439` defines affected-stage run token statistics; `DriverOutcomes` groups by a family's first launch driver. Neither is automatically an execution-duration cohort.                                                                |
| Existing waits are not a durable expiry counter.                                                   | `tools/boss/engine/completion/src/wait_registry.rs:208-240` detects/logs expiry; `work-db/src/execution_wait_history.rs:1-49` records human-wait transitions. Neither is evidence of every declared-wait expiry.                                                                     |
| Existing stale-worker paths provide event producers.                                               | `tools/boss/engine/core/src/stale_worker_sweep.rs:1726-1743` marks an execution orphaned before teardown. Count successful stale-reap decisions, not scans or generic orphaned statuses.                                                                                             |
| The advertised guardrail has no corresponding duration/counter report.                             | `tools/boss/docs/token-experiments.md:123-126`; `core/src/cost_report/outcomes.rs:651-666` reports merge/ready latency. Update the documentation with the implementation, not by asserting the old guardrail already exists.                                                         |

The earlier host-suspension document proposes paired clocks and a ledger, but this checkout has no `host-suspension` crate or registered suspension storage. That is a proposal to reuse, not an available implementation. No recorded decision was found defining whether experiment duration excludes engine downtime; this design makes that decision explicitly below. Before implementing the clock tasks, check the default branch and existing ownership again and reuse any landed work; do not build on another PR's branch or duplicate its subsystem.

## Alternatives considered

### Use active time as the sole duration guardrail

Rejected because ending turns during waits changes the measurement by construction even if completion gets slower. Active time remains useful for agent workload, as the existing Active column demonstrates; that precedent supports retaining it, not using it as elapsed completion latency. A fixture with identical execution boundaries and different turn segmentation must produce equal primary guardrails and potentially different active totals.

### Use raw wall time everywhere

This is the first deliverable and preserves continuity with merge/ready reporting. It cannot alone meet the sleep-corrected goal: a one-hour suspended host adds an hour despite no possible local execution progress. Retain raw wall time alongside correction so users can see that difference and audit corrections.

### Subtract every heartbeat gap as downtime or sleep

Rejected as a point estimate. A late heartbeat can be scheduler delay, blocked persistence, engine failure or host sleep; a detached worker can continue through engine failure. Existing wall-clock timestamps are valid event labels but do not prove the cause of gaps. Store bounds and provenance instead of inventing a precise unavailable interval.

### Make IOKit notifications the only clock authority

Not selected. They can refine sleep boundaries but do not recover events missed while the engine is stopped, and require a power-notification lifecycle. The existing suspension proposal's clock pair provides a reusable duration source independent of the app. This design validates that choice rather than pretending to run a comparative study: if real host testing cannot meet its accuracy/coverage contract, revisit the detector before claiming corrected coverage. IOKit can then supplement boundary evidence; it is not an unplanned parallel implementation.

## Chosen approach

### Metric contract and invariants

| Metric                                         | Sample and definition                                                                                                                  | Missingness and display                                                                                                                                                                    |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `agent_active_ms`                              | Provider-reported sum of distinct completed turns per run; tools, polling and retry time are included according to provider semantics. | Preserve raw values and source. Report supported, measured, partial, missing and sleep-overlap/unknown counts. A measured zero is valid only with an explicit record.                      |
| Execution active duration                      | Sum of run active durations for one execution, including recovered runs once each.                                                     | Only complete executions whose contributing runs are complete active measurements enter complete-sample statistics. Partial sums may be shown as lower bounds, never as complete samples.  |
| `execution_wall_ms`                            | `1000 * (finished_at - started_at)` for a terminal, started execution.                                                                 | Historical precision is seconds despite the millisecond unit. Negative/inconsistent timestamps are invalid, not clamped to zero. Includes sleep, engine outages and all intervening waits. |
| `execution_wall_ms_excl_sleep`                 | Execution elapsed duration minus the union of host suspension overlaps.                                                                | Present only with sufficient clock/host coverage to determine the overlap; expose precision/error bounds. Label “Wall, excluding host sleep.”                                              |
| `execution_wall_ms_excl_sleep_and_engine_down` | Elapsed duration minus the union of suspension and confirmed engine-unavailable intervals.                                             | Diagnostic only, labelled “Wall, excluding sleep and engine downtime”; never relabel as worker time. Unknown crash bounds mean no point value.                                             |

The primary `blocking_waits` guardrail is raw execution wall duration within one actual execution driver and arm, until corrected coverage supports an explicitly selected, versioned sleep-excluded comparison. Engine-down-adjusted duration never replaces this primary metric: it could hide worker progress and outages caused by a treatment. Network/quota/CI/human waits after first start remain included. Queue time before first start is excluded.

Keep the metric basis in the response and UI. Do not silently switch from raw to corrected data when a new engine deploys. A change to the experiment's measurement basis requires a new experiment version or a new explicitly labelled evaluation window, consistent with coordinator guidance.

A report uses one `as_of` time. Running executions are right-censored: show their current age separately, but exclude them from completed-duration quantiles and count them. Failed, cancelled and reaped executions with valid start/end timestamps remain in the completed population, with outcome breakdowns; never-started failures have their own count. This avoids presenting a fast-success-only sample as all executions. A resumed execution uses its first start through final finish, including the gap; a new execution is a new sample.

For each metric return `eligible`, `measured`, `missing`, `partial`, `unsupported`, `invalid` and `censored` counts with mutually exclusive eligibility classifications, plus orthogonal caveat counts. Define eligible as the terminal, started population; measured plus missing/partial/unsupported/invalid equals eligible. Censored and never-started counts sit outside that denominator. Run-active coverage uses runs as its denominator and must be named accordingly. No samples means null mean/median/p90, not zero. Median averages the middle pair; p90 uses nearest rank `ceil(0.9*n)`. Sum and mean include measured samples only and carry their counts.

### Query and cohort semantics

Extend the existing cost/usage report response with a duration section; do not introduce another RPC verb. Duration grouping supports recorded driver × pipeline stage × execution kind × experiment arm using the existing dimension vocabulary. Keep the current run-created-time selection for token/active-run figures. Execution duration uses first execution start in `[since, until)` and follows selected executions to `as_of`, even if their last run is outside the window; label these different window bases. Read selected executions directly, including ones without token records, rather than deduplicating only whatever runs happened to enter a token window.

One execution contributes once to each applicable duration group. Reuse existing stage classification, with an explicit ambiguous bucket when its contributing runs cannot yield one stage; never duplicate wall time across run models or stages. Driver comes from the execution's recorded launch tuple, with unknown distinct from current-routing inference. Model/run filters that cannot define an unambiguous execution cohort must return an explanatory unavailable duration section instead of selecting an arbitrary run.

Experiment duration lives in a named execution-statistics field adjacent to `AffectedStageRunStats`, not in its run count. Reuse family eligibility and arm-consistency rules, then select executions matching the affected stage/predicate, once per execution. Preserve existing family-first-driver outcomes. Add separately labelled actual-execution-driver rows for duration and operational counters; mixed-driver families must not be misattributed to their first driver. Compare arms only within matching metric basis, driver, stage and kind.

Reuse the existing minimum-family comparability rule, and additionally require the measured metric cohort in each arm to meet the same minimum in distinct families. Show incomplete coverage and censoring even if a delta can be computed; a delta is not a causal verdict. Report absolute and relative median deltas; relative delta is null when the control median is zero. The quarter-increase guardrail is a displayed comparison, not automatic experiment shutdown.

### Host clock and interval evidence

Use a small `boss-host-suspension` crate with injectable paired-clock samples and a macOS adapter, following the prior design. Pair a continuous clock with an awake clock and persist the boot identity, host identity, epoch anchor and units. Validate the adapter's actual sleep behavior on the target OS; do not assume a generic `Instant` has identical semantics on all targets. An unsupported platform returns unsupported coverage, not an all-awake claim.

Persist clock samples at engine start, orderly stop, execution boundary and the existing periodic lifecycle cadence. The difference between continuous and awake deltas gives suspended duration within a sample bracket. It does **not** locate every suspension edge inside that bracket. Store the bracket, measured suspended amount and boundary uncertainty, not a fabricated exact `[sleep_start, sleep_end)` interval. If the execution contains the entire bracket, its suspended contribution is known; for partial overlap use bounds, and emit no point correction unless those bounds coincide within the documented measurement resolution. This also governs turn overlap: `yes`, `no`, or `unknown`, never guessed from an end timestamp alone.

Use epoch anchors for historical joins and boot-relative clocks for elapsed arithmetic where available. Detect clock resets, reboot and epoch discontinuities; do not subtract readings across boots. Preserve raw wall values with a clock-discontinuity caveat; correction is unavailable when epochs cannot be reconciled. Same-boot samples bracketing an engine restart can recover suspended quantity; they cannot establish exactly when an unclean engine exit occurred.

Store an engine session identifier, durable last-observed sample, optional orderly shutdown sample and next startup sample. An orderly shutdown-to-start interval is confirmed engine unavailability. After a crash the actual exit lies between last observation and restart: keep lower/upper bounds, and call the gap uncertain. Do not rewrite the entire gap as downtime. Detached workers make engine unavailability a diagnostic dimension, not proof of worker inactivity.

Store this evidence in work-db with indexed host/boot/time lookup, bounded window reads and additive migrations using unique UTC migration ids with `legacy_version: None`. A new evidence table avoids touching every execution writer. Add query-time projections to execution report rows rather than mutable derived totals on every execution. Retain evidence for as long as dependent execution records; any future compaction must preserve overlap quantities and uncertainty. Union overlaps before subtracting so simultaneous downtime and sleep are counted once. Report corrected coverage start explicitly; no historical pre-ledger backfill from absence of logs.

### Active-time repair and sleep caveats

The existing active-time repair owns format discovery, capture recovery, measured-run count and missing-sum behavior. It must establish what “measured” means versus “all turns accounted for”; subsequent duration work consumes its landed contract and adds a completeness caveat if that repair can prove only presence. This design does not claim the missing-record cause is known or create a second investigation task.

The turn caveat task preserves provider totals. Where genuine turn start/end timestamps exist, associate turn identities with host brackets and flag possible/confirmed sleep overlap. Where only a duration is supplied, overlap is unknown; deriving start from end minus duration is not proof unless the provider format's duration semantics are established. Parent/subagent overlap is intentional workload summation, not a reason to cap active duration at wall duration. Use complete, explicitly unflagged samples for a sleep-clean active comparison, and show the excluded count separately from raw active statistics.

Runs with a per-run turn-timing capture carry explicit completeness evidence: a captured run whose turn rows reconcile with its recorded active total, with no open or untimed turns and every delegated subagent transcript available, enters the complete-active cohort as measured. Runs without a capture (legacy rows and drivers that emit no turn records) stay unproven partial lower bounds, so the complete-active cohort grows only by captured runs proven complete. Sleep overlap is evaluated against each run's own recorded host, falling back to the execution's host only for legacy runs with no run host.

### Guardrail events

Persist typed events for successful stale-reap transitions and declared waits that actually expire without an earlier cancellation/superseding renewal. Reuse work-db persistence conventions and wait lifecycle producers, not human-wait history or parsing warning strings. Give waits durable identities and generations; reconcile overdue durable waits after restart. Record expiry at its deadline and observation time separately. An atomic state transition plus unique event key prevents repeated polls/restarts from counting twice. A reap decision counts once per execution; report physical cleanup failure separately rather than pretending each cleanup retry is a new reap.

Project event counts onto the same selected executions and recorded arms/drivers as duration. Show both event count and affected-execution count/rate with eligible denominators and instrumentation coverage start. An old execution with no event history is unknown, not evidence of zero. No change to wait expiry or stale-worker policy is implied.

### CLI and app surfaces

`boss cost rows` adds a duration block with sample unit, window basis, mean/median/p90, coverage and correction caveats. Existing JSON token fields stay compatible; new optional duration objects are defaultable. `boss cost experiment` adds execution-duration and guardrail tables by actual driver and arm, without changing the meaning of existing family outcomes.

The Token Usage Breakdown tab receives the same server-computed statistics at each supported group: total Active with measured-run coverage, mean/median/p90 execution Active, raw Wall and sleep-excluded Wall. Use an expandable duration detail area to avoid widening every existing column. Show unavailable as an em dash plus reason; corrected zero remains `0s`. Label whether Active is raw or sleep-clean. Keep engine-down adjustment in details with its uncertainty, and expose current age/censored counts separately.

The Experiments tab displays matching driver/stage/kind arm rows, basis, counts and deltas plus reap/expiry rates. Never average child medians to form a parent or recompute a quantile from group aggregates in Swift. Older-engine decoding shows “not reported”; older clients ignore new optional fields. Add deterministic capture fixtures for no samples, partial coverage, mixed drivers, sleep uncertainty and long durations.

### Validation and rollout

This is validation of a chosen design, not a study selecting between clocks. Unit tests cover quantiles, zero versus null, multi-run executions, retries/resume, duplicate turns, partial samples, overlap union, reboot, epoch jumps, crash bounds and historical gaps. Work-db tests exercise fresh schema and upgrade paths. Integration tests use the actual isolated engine, real persistence and existing report handlers, then CLI and Swift decoding; a manually assembled JSON response alone cannot validate the capture path.

For clock acceptance, run an isolated engine through one actual sleep/wake and orderly restart; verify persisted samples and queried execution totals agree within their published bounds. Do not suspend the user's machine autonomously: an owner-controlled sleep observation is required evidence before claiming real-sleep acceptance. Crash/restart and wait-expiry tests must exercise real storage and producers via Bazel tests. UI capture uses the documented isolated `--capture-to` path, with registered screenshots showing coverage and basis labels. All builds/tests use Bazel and ordinary pre-push validation uses `bin/checkleft run`.

Deploy additive fields and storage first; no historical corrected values appear until sufficient evidence exists. The clock-only PR has a live diagnostic caller but does not yet affect reports. Guardrail instrumentation similarly precedes its report consumer. Disclose these intermediate limitations in each PR. Completion requires CLI/app parity and end-to-end evidence, not merely green arithmetic tests.

## Risks / open questions

- Clock-pair quantity is stronger evidence than inferred interval location. The bounded model intentionally leaves some boundary-crossing executions uncorrected; real sleep validation must measure how much coverage this costs before claiming full corrected coverage.
- The existing active-time repair may reveal provider/version-specific omissions or insufficient evidence of complete runs. Its implementation must record that distinction; this design must be amended if it changes the meaning of a sample.
- Engine downtime exclusion is an explicit diagnostic choice here. Reviewers should evaluate that distinction before implementation; it must not quietly become the primary experiment guardrail.
- Completed-only quantiles can conceal slow in-flight executions. Censoring counts, current ages and failure distributions are mandatory; this design does not introduce survival estimates.
- The earlier suspension project may land while these tasks are scheduled. Reuse its implementation and reconcile semantics on main; this is not permission to create a competing ledger or depend on an unmerged branch.
- Large existing report/Swift files may require extraction to stay under file-size checks. Estimates below reserve room for dedicated duration files and tests, and stay below the repository's 30-file gate and planning ceiling of 25 files.

## Proposed implementation task breakdown

Breakdown size: 8 entries (8 in-scope, 0 deferred) — raw duration reporting, a host clock adapter, durable interval evidence, corrected projection, turn caveats, guardrail events, experiment reporting and the app each have a distinct implementation and review boundary.

The active-time capture repair already running in this project is not an entry and must not be filed again. “Existing active-time repair” below denotes that external prerequisite; its PR must land on the default branch before dependent work starts. Raw duration reporting, host clock sampling and guardrail events can otherwise proceed independently. Durable timing evidence follows guardrail events as well as clock sampling because both substantially edit work-db migration registration and schema initialization; integrate earlier changes preservingly. Corrected projection follows raw reporting, and turn caveats follow corrected projection because they share the duration projection contract. Experiment reporting follows corrected projection to avoid simultaneous edits to shared report types. App work follows the completed response contract. Incidental build-file overlap does not require further serialization.

### Report raw execution duration and coverage

Scope: in-scope

Extend the existing usage/cost response and CLI rows with distinct execution samples, raw wall and complete-active statistics, using the landed active coverage contract. Include direct execution selection independent of token presence and the stated window/filter semantics; keep corrected fields unavailable until evidence exists.

**Major deliverables:**

1. Shared duration aggregation and optional wire objects with all denominator/censoring rules and actual launch-driver attribution.
2. CLI rows output plus database/report integration tests for no-token, multi-run, resumed, unfinished and invalid executions.

**Likely changed files:**

- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/engine/usage-report/src/duration.rs` (new)
- `tools/boss/engine/usage-report/src/duration_tests.rs` (new)
- `tools/boss/engine/usage-report/src/lib.rs`
- `tools/boss/engine/usage-report/src/record.rs`
- `tools/boss/engine/usage-report/src/rows.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/work-db/src/cost_report_guide_tests.rs`
- `tools/boss/engine/core/src/cost_report.rs`
- `tools/boss/engine/app/src/app/cost.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/cli/src/cost_duration_tests.rs` (new)
- `tools/boss/engine/core/src/storage_orchestration_tests/cost_report.rs`

Estimated size: ~14 files / ~1200 changed lines

Effort: large

Dependencies: existing active-time repair; none of the other entries.

### Add host clock sampling with an exercised engine caller

Scope: in-scope

Implement the clock-pair abstraction and platform adapter, reusing any landed suspension work. Integrate a diagnostic sampler in engine lifecycle so the crate has a real caller; persistence and report correction remain in the next entries. Validate the chosen clock semantics with an isolated real sleep observation and publish uncertainty.

**Major deliverables:**

1. Injectable clock samples, host/boot identity and bounded suspension-quantity calculation with reset tests.
2. Engine diagnostic sampling and isolated sleep acceptance procedure/results, without changing operational horizons.

**Likely changed files:**

- `tools/boss/engine/host-suspension/BUILD.bazel` (new)
- `tools/boss/engine/host-suspension/Cargo.toml` (new)
- `tools/boss/engine/host-suspension/src/lib.rs` (new)
- `tools/boss/engine/host-suspension/src/macos.rs` (new)
- `tools/boss/engine/host-suspension/src/tests.rs` (new)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/main.rs`
- `tools/boss/engine/core/src/host_timing.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if third-party metadata changes)
- `tools/boss/docs/host-timing.md` (new)

Estimated size: ~14 files / ~850 changed lines

Effort: large

Dependencies: none.

### Persist execution guardrail events

Scope: in-scope

Add durable, idempotent wait lifecycle/expiry and successful stale-reap evidence with execution identity. Exercise the actual producers and restart reconciliation; this capability is deliberately independent of duration clocks and changes no timeout policies.

**Major deliverables:**

1. Typed event storage, wait generations, coverage start and unique keys with fresh/upgrade tests.
2. Reap and expiry producer integration plus repeated-poll, renewal, cancellation and restart tests.

**Likely changed files:**

- `tools/boss/engine/work-db/src/execution_guardrails.rs` (new)
- `tools/boss/engine/work-db/src/execution_guardrails_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/completion/src/wait_registry.rs`
- `tools/boss/engine/core/src/stale_worker_sweep.rs`
- `tools/boss/engine/core/src/stale_worker_sweep_tests.rs`
- `tools/boss/engine/core/src/main.rs`
- `tools/boss/engine/core/src/guardrail_reconcile.rs` (new)
- `tools/boss/engine/core/src/lib.rs`

Estimated size: ~12 files / ~1100 changed lines

Effort: large

Dependencies: none.

### Persist host timing and engine availability evidence

Scope: in-scope

Connect host samples to work-db, execution boundaries and engine lifecycle, storing suspension brackets, session boundaries and uncertainty. This is an exercised capture subsystem; it must not claim precise crash or sleep edges that were not observed.

**Major deliverables:**

1. Additive indexed ledger and session storage with independent UTC migration and fresh/upgrade tests.
2. Durable sampling at lifecycle/execution boundaries and restart recovery, tested through an isolated engine and bounded queries.

**Likely changed files:**

- `tools/boss/engine/work-db/src/host_timing.rs` (new)
- `tools/boss/engine/work-db/src/host_timing_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/executions_runs.rs`
- `tools/boss/engine/core/src/host_timing.rs`
- `tools/boss/engine/core/src/main.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/host_timing.rs` (new)
- `tools/boss/engine/core/src/storage_orchestration_tests/mod.rs`
- `tools/boss/docs/host-timing.md`

Estimated size: ~12 files / ~1100 changed lines

Effort: large

Dependencies: Add host clock sampling with an exercised engine caller; Persist execution guardrail events (shared migration/lifecycle integration order).

### Expose corrected execution duration with uncertainty

Scope: in-scope

Project the ledger onto execution duration rows and aggregate only adequately covered samples. Add the separate engine-unavailable adjustment and diagnostic bounds, with overlap union, host matching and discontinuity handling; make these visible in CLI rows.

**Major deliverables:**

1. Sleep and engine-down overlap projection with quality, coverage start and nullable corrections.
2. Report/CLI integration and persisted-ledger tests covering partial brackets, double subtraction, clock jumps, reboot and historical gaps.

**Likely changed files:**

- `tools/boss/engine/work-db/src/host_timing.rs`
- `tools/boss/engine/work-db/src/host_timing_tests.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/usage-report/src/record.rs`
- `tools/boss/engine/usage-report/src/duration.rs`
- `tools/boss/engine/usage-report/src/duration_tests.rs`
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/engine/core/src/cost_report.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/cost_report.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/cli/src/cost_duration_tests.rs`

Estimated size: ~12 files / ~950 changed lines

Effort: large

Dependencies: Report raw execution duration and coverage; Persist host timing and engine availability evidence.

### Flag active measurements overlapping sleep

Scope: in-scope

Extend the repaired capture path to retain available turn boundary evidence and project sleep caveats. Keep provider-reported active totals unchanged; expose unknown timing and incomplete turns, and support a separately labelled sleep-clean active sample.

**Major deliverables:**

1. Turn evidence/caveat capture and storage without invented timestamps or duplicated turn identities.
2. Report projection and CLI caveats with real-format fixtures covering absent bounds, nested turns and partial sleep brackets.

**Likely changed files:**

- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/core/src/run_cost/turn_timing_tests.rs` (new)
- `tools/boss/engine/work-db/src/turn_timing.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/usage-report/src/record.rs`
- `tools/boss/engine/usage-report/src/duration.rs`
- `tools/boss/engine/usage-report/src/duration_tests.rs`
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/cli/src/cost_cmds.rs`

Estimated size: ~13 files / ~1000 changed lines

Effort: large

Dependencies: existing active-time repair; Expose corrected execution duration with uncertainty.

### Report experiment execution duration and operational guardrails

Scope: in-scope

Extend experiment outcomes and the CLI with execution-based duration distributions and persisted reap/expiry counters by actual execution driver, stage, kind and arm. Preserve the family outcome cohort and distinguish its driver attribution. Correct the blocking-waits documentation and basis/version guidance in the same change.

**Major deliverables:**

1. Execution cohort statistics, measured-family comparability, coverage-aware deltas and event denominators.
2. CLI tables and integration tests for mixed drivers, missing measurements, ongoing executions and old instrumentation, plus corrected metric documentation.

**Likely changed files:**

- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/engine/core/src/cost_report/outcomes.rs`
- `tools/boss/engine/core/src/cost_report/duration_outcomes.rs` (new)
- `tools/boss/engine/core/src/storage_orchestration_tests/experiment_outcomes.rs`
- `tools/boss/engine/work-db/src/family_outcomes.rs`
- `tools/boss/engine/work-db/src/family_outcomes_tests.rs`
- `tools/boss/engine/work-db/src/execution_guardrails.rs`
- `tools/boss/engine/usage-report/src/duration.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/cli/src/cost_experiment_tests.rs`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~11 files / ~1200 changed lines

Effort: large

Dependencies: Persist execution guardrail events; Flag active measurements overlapping sleep (ordered shared report contract).

### Show duration and guardrails in the Token Usage window

Scope: in-scope

Render server-computed distributions, coverage and clock caveats in Breakdown and Experiments with compatible decoding. Validate the genuine engine-to-app path and isolated captures, including missing/partial data; no client-side averaging of medians.

**Major deliverables:**

1. Breakdown duration detail and Experiments actual-driver/arm duration and counter rows, with units, basis, coverage and uncertainty.
2. Decoder/render tests and isolated end-to-end fixtures/captures verifying CLI/app parity and older-engine unavailable states.

**Likely changed files:**

- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageDurationView.swift` (new)
- `tools/boss/app-macos/Sources/TokenUsageWindow.swift`
- `tools/boss/app-macos/Sources/TokenUsageTree.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentsView.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentComparison.swift`
- `tools/boss/app-macos/Sources/TokenUsageCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageDurationTests.swift` (new)
- `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift`
- `tools/boss/engine/usage-report/fixtures/token-usage-seed.sql`
- `tools/boss/app-macos/BUILD.bazel`

Estimated size: ~12 files / ~1200 changed lines

Effort: large

Dependencies: Report experiment execution duration and operational guardrails.
