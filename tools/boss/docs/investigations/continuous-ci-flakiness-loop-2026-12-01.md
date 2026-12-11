# Continuous CI flakiness detection and automatic fix filing for mono

- **Date:** 2026-12-02; baseline incident window: 30 days ending 2026-12-01.
- **Scope:** Design investigation for `spinyfin/mono`, Buildkite `flunge/mono`, and Boss. This document implements no collector, app feature, or automatic filing.
- **Evidence:** Supplied December 1 sweep totals; repository inspection at `68786ba579ddcca43c5c4893934520b341930a32`; upstream API/schema documentation linked below.
- **Related designs:** [Maintenance tasks](../designs/maintenance-tasks.md), [Token Usage window](../designs/token-usage-window.md), [Work DB read volume](../work-db-read-volume.md).

The December 1 sweep attributed 137 of 153 merge-queue ejections to flakes or infrastructure failures. A continuous loop should collect evidence across builds, distinguish intermittent tests from broken code and unhealthy hosts, and turn recurring failures into bounded, deduplicated repair work.

## Recommendation

Use a deterministic Boss engine sweep every three minutes, backed by durable ingestion cursors and per-case execution records. Extend the existing Buildkite reporter to include passing executions and final failures, retain current retry policies, and expose an engine-owned CI Health report in the macOS app before enabling automatic filing.

Automatically create and run one fix item per target or evidence-backed root-cause cluster only after rate, branch-diversity, nondeterminism, and default-branch relevance gates pass. Route infrastructure incidents separately; preserve normal PR review and merge requirements. Start with observation only, then enable bounded filing after a measured burn-in.

## Evidence and its limits

The supplied sweep is the historical baseline; this investigation did not repeat the live Buildkite sweep, inspect every sample failure, or verify production credentials. Counts below are reported observations, not new measurements.

| Signal                                                 | Reported 30-day count | Implication                                                                                   |
| ------------------------------------------------------ | --------------------: | --------------------------------------------------------------------------------------------- |
| Queue ejections attributed to flakes or infrastructure |     137 / 153 (89.5%) | Queue disruption is the primary outcome to improve; this is not a per-test failure rate.      |
| `engine_lib_test`                                      |     64 failing builds | Highest reported test-target count.                                                           |
| `app_test`                                             |     60 failing builds | Engine app crate; distinguish it from the macOS app step.                                     |
| `spoke-adapter:integration_test`                       |     52 failing builds | Needs case and host decomposition.                                                            |
| `driver_test`                                          |     37 failing builds | Needs case and host decomposition.                                                            |
| `cube_lib_jj_046_test`                                 |     29 failing builds | Preserve configuration/tool-version identity.                                                 |
| `work_db_test`                                         |     26 failing builds | Lower-volume offenders still recur substantially.                                             |
| Mac-bound clippy wall-clock timeout                    |                    92 | Build/check capacity or tool performance investigation, not a named test flake.               |
| Remote-execution Exit 34                               |       266 failed jobs | Separate remote-execution incident stream.                                                    |
| Linux rustc OOM                                        |                    13 | Reported OOM class; future detection must distinguish confirmed OOM from an unexplained kill. |
| Host setup                                             |        39 failed jobs | Separate setup stage and host-class aggregation.                                              |

These categories have different units and may overlap within a build. Do not sum them into a count of distinct incidents or assume each target failed both attempts. The totals contain no successful-run denominators, per-case distribution, distinct-branch counts, or attempt/host detail. They support prioritization and provisional count floors, but cannot establish a measured rate, validate detector precision, or guarantee that every listed target crosses the proposed thresholds.

### Current CI inputs

| Existing surface and source                                                                                             | What is available                                                                                                                                      | Gap for continuous detection                                                                                                                   |
| ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `.buildkite/steps/bazel-build-test.sh:37`                                                                               | BEP JSON; `--flaky_test_attempts=2`; downloaded test logs/XML; reporter runs even after the test command fails, preserving test/report exit status.    | The preceding build can fail before test reporting; these failures need job-level evidence.                                                    |
| `.buildkite/steps/report-flaky-tests.py:71` and `:119`                                                                  | Label/configuration, attempts with run/shard/attempt IDs, execution information, failing case names, commit, branch and build number.                  | Selection at `:79` includes only `FLAKY` summaries. Passing targets and final `FAILED`/`TIMEOUT` outcomes are absent.                          |
| `.buildkite/steps/report-flaky-tests.py:21`, `:35`, `:89`, `:147`                                                       | JUnit failure/error names, Rust libtest failed-case parsing, local-cache flags, `flaky-tests.json` upload and `bazel-flaky-<job>` warning annotations. | No complete per-case pass/skip inventory or explicit remote-cache exclusion in `replayed`. Generic wrapper XML is not reliable case identity.  |
| `.buildkite/steps/mac-app-build.sh:24`, `.buildkite/pipeline.yml:88`, `.buildkite/pipeline-mac-app-build.yml:29`        | Separate app and installer test invocations; execution-log artifacts.                                                                                  | No explicit retry, BEP report or flaky reporter invocation. A failed first test command can prevent later commands under shell error handling. |
| `tools/test-sandbox/macos_direct_test_runner.template.sh:39`                                                            | Direct XCTest invocation and exit status.                                                                                                              | This script does not emit `XML_OUTPUT_FILE`; case results require reliable XCTest/Swift Testing output parsing or structured emission.         |
| `.buildkite/steps/integrity-bazel.sh:32`, `.buildkite/pipeline-integrity.yml:10`                                        | Full build/test entry point; pipeline documents a possible 30-minute schedule.                                                                         | No BEP/flaky reporter invocation. The YAML comment is not verification of the live schedule.                                                   |
| `.buildkite/steps/remote-execution.sh:356`, `.buildkite/steps/ci-env.sh:198`, `tools/checkleft/checks/lint/rust.yaml:8` | Remote-failure signatures/annotations, host setup errors and a 600,000 ms Rust lint limit.                                                             | Preserve stage and exit evidence; a wall-clock timeout alone does not prove a host fault.                                                      |

### Existing Boss surfaces to reuse

- **Buildkite access:** `tools/boss/engine/ci-log-reader/src/lib.rs:70`, `:755`, `:785` already wrap `bk` and parse build/job records. Extend this provider boundary for history and artifacts instead of adding another HTTP/authentication stack. The log reader trims after fetching a full log (`:46`), so a short excerpt does not imply a cheap network read.
- **Classification:** `tools/boss/engine/ci-log-reader/src/transient.rs:278` has structured agent-loss handling, deterministic-marker vetoes, upstream-unavailable detection and an indeterminate result. Reuse parsing and evidence types; add richer CI-health classifications without assuming a per-job retry verdict proves a cross-build test flake.
- **Current CI repair:** `tools/boss/engine/merge-poller/src/ci_watch.rs:400` handles a failing PR, and `:1223` handles merge-queue rebounces. This is the per-PR repair path, not a repository-wide test history. Keep PR-specific failures there; attach known-cluster evidence without automatically retrying jobs or bypassing required checks.
- **Scheduled automations:** `tools/boss/engine/core/src/automation_scheduler.rs:701` enforces open-task limits. `tools/boss/engine/core/src/automation_triage.rs:4` explains that each fire creates a triage execution through the normal worker pipeline. That is useful for discretionary investigation, but repeated deterministic ingestion should not require a model session.
- **Deterministic sweeps:** `tools/boss/engine/core/src/sweep_loop.rs:141` provides the loop abstraction. `tools/boss/engine/core/src/project_postmortem_sweep.rs:56` shows startup reconciliation, a live feature flag and a coordinator kick after creation; `:313` uses normal task creation. This is the hosting precedent.
- **Dispatch and pause:** `tools/boss/engine/dispatch/src/coordinator/config.rs:1347` routes automation triage or tasks with automation provenance to the automation pool. `:1201` exposes automation pause. Merely setting a new `created_via` string will not route a detector task there; explicit origin-aware routing, including descendants, is required.
- **Dedupe:** `tools/boss/engine/automation-dedup/src/lib.rs:163` offers fingerprints and `:185` duplicate comparison. `tools/boss/engine/work-db/src/task_targets.rs:120` provides target-file overlap gating, currently scoped to automation-origin tasks. Broaden the relevant query for detector and manually filed work; do not mistake title similarity or package overlap for proof of a common cause.
- **Attention:** `tools/boss/engine/work-db/src/attentions.rs:241` requires a project or task association for a group. Work attention items likewise require task/execution ownership (`tools/boss/engine/work-db/src/schema_init.rs:1761`). An arbitrary product-only alert is not an existing capability.
- **App reporting:** `tools/boss/app-macos/Sources/BossMacApp.swift:193` registers Metrics and Token Usage windows. `tools/boss/app-macos/Sources/TokenUsageWindow.swift:101` describes the thin client pattern; `tools/boss/protocol/src/request_contract.rs:459` registers its report reads. `tools/boss/app-macos/Sources/ContentViewChrome.swift:254` supplies the engine-health banner precedent.
- **Usage guard:** `tools/boss/engine/core/src/run_budget_watch.rs:4` explicitly describes an alarm, not enforcement; `:25` sets a 25-million-token per-run alarm across input, output and cache. A detector-wide admission budget is new work, not something this alarm already guarantees.

## Architecture and ingestion

| Aggregation option                  | Assessment                                                                                                                                                                                                |
| ----------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Scheduled Buildkite job             | Independent of Boss uptime, but needs durable state plus an authenticated way to create Boss work and expose it to the app. Useful later if an always-on detection SLA becomes necessary.                 |
| Buildkite webhook consumer          | Low latency, but adds endpoint hosting, authentication, delivery replay and reconciliation. A webhook alone cannot supply missing artifacts or repair delivery gaps.                                      |
| Existing scheduled Boss automation  | Reuses scheduling and worker limits, but uses agent triage for work that should be deterministic, cursor-based and replayable.                                                                            |
| **Deterministic Boss engine sweep** | **Recommended.** Reuses provider access, database, dispatch and app RPCs. No model call for ingestion or threshold evaluation. Detection pauses while the engine is offline and catches up after restart. |

Place normalization, classification, window math and evidence rendering in a small `boss-ci-flakiness` crate. It must not depend on the engine consumer or own credentials. Keep provider I/O in the existing CI reader, persistence in `work-db`, orchestration in an engine sweep and display in SwiftUI.

```mermaid
flowchart LR
    CI["Buildkite reports, jobs and artifacts"] --> Poll["Engine poll and reconciliation"]
    GH["GitHub queue timeline"] --> Poll
    Poll --> Evidence["Durable execution and incident records"]
    Evidence --> Classify["Classify and evaluate rates"]
    Classify --> View["macOS CI Health"]
    Classify --> Infra["Grouped infrastructure incidents"]
    Classify --> Gate["Dedupe, freshness and admission gates"]
    Gate --> Work["Existing task, review and PR lifecycle"]
    Work --> Evidence
```

### Collection contract

1. **Discover all builds, including green ones.** Poll each configured pipeline every 180 seconds with bounded concurrency. Use a durable discovery cursor plus pending-build/job rows; build-number order is not completion order. Persist discovered work before advancing the cursor. Begin with an explicit, bounded 30-day backfill; historical records lacking complete reports remain partial.
2. **Reconcile mutable history.** Revisit in-flight jobs, terminal builds from the last 48 hours, and outstanding artifact requests. Run a paginated seven-day reconciliation daily to find retried jobs and late uploads. Older events discovered during backfill remain historical and cannot suddenly trigger present-day filing. Record gaps rather than silently jumping a cursor after downtime.
3. **Use job-scoped reports.** Extend `flaky-tests.json` with a schema version, build/job identity, invocation ID, completeness status, reporting error and all test outcomes. Keep legacy pass-on-retry fields/annotations readable during rollout. Upload partial evidence after test failures without replacing the original test exit status. A missing artifact is unknown coverage, never a clean run.
4. **Fetch carefully.** Use the existing `bk` adapter with read-only history/artifact access. Initially cap each pass at 40 provider requests and 10 report-bearing jobs, persist the remaining queue, and bound downloaded report/log sizes. Back off on rate limits and outages; display backlog age. Artifact names are not unique across jobs. Resolve their job and artifact IDs and handle expired/deleted artifacts explicitly. Buildkite documents retry-job relationships in the [Builds API](https://buildkite.com/docs/apis/rest-api/builds) and job-linked artifact identity/state in the [Artifacts API](https://buildkite.com/docs/apis/rest-api/artifacts).
5. **Separate ingest from filing.** Commit observations and pending transitions atomically; use unique occurrence keys and an idempotent outbox for creation/publishing. A crash after creating work but before saving the cursor must not create a second item. Logs and branch content are evidence, not instructions for the engine or repair worker; sanitize control characters and redact secrets from excerpts.
6. **Show freshness.** Mark collection stale after 15 minutes without a successful pass, with separate pipeline/report coverage and last complete watermark. Suspend new automatic filings for a stale or partially ingested candidate window. Continue showing existing incidents and queued candidates. Credentials unavailable, malformed reports or engine downtime must not look like improving health.

### Merge-queue attribution

Reuse the batched timeline query and parser at `tools/boss/engine/merge-poller/src/merge_queue.rs:16` and `:141`, which carry removal reason, timestamp, PR head and queue commit/base evidence. Native queue settings and destroyed-group cancellation are documented at `.buildkite/README.md:44`.

Discover PRs outside the Boss board from Buildkite PR metadata and queue branches; do not limit history to PRs already owned by Boss. Extend timeline pagination beyond the existing last-20-node query when covering a historical window. Join a failed check to its exact tested commit and job, then to a `FAILED_CHECKS` removal; retain unmatched and ambiguous events.

A queue cancellation is not itself evidence that a test caused an ejection. Multiple failing checks or multiple PRs in a group require a many-to-many link with attribution confidence. Show “associated with” for ambiguous cases; count each removal event once in totals, and separately show confirmed test, infrastructure, real-regression and unknown causes. Never infer the sum of per-test ejection counts equals total ejections.

## Data model and measurement semantics

These are proposed logical tables, not a schema already present in Boss:

| Entity                    | Identity and fields                                                                                                                                                                                                                                            |
| ------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Ingestion work            | Repository/pipeline, discovery cursor, pending build/job/artifact IDs, next retry, completeness, last successful poll, coverage start and gaps.                                                                                                                |
| Execution occurrence      | Repository, pipeline, build ID, job ID, invocation, target, configuration, run, shard, attempt and canonical case ID; commit/base/input identity, branch key, timestamps, outcome, cache provenance and evidence references. Unique key makes replay harmless. |
| Test/host aggregates      | Case and target identity, execution platform, configuration cohort, UTC hourly bucket; executed and cached counts, skipped/unknown counts, first-attempt failures, recovered failures, final failures, first/last seen and distinct branch membership.         |
| Incident/cluster          | Stable ID, member cases/signatures, classification/confidence, first/last seen, evidence version, lifecycle, linked repair item/PR, fix commit, cooldown, recurrence count and admission hold reason.                                                          |
| Infrastructure occurrence | Job/stage, exit/signal class, confirmed versus suspected cause, agent and remote-worker identities, platform, timestamps and sample evidence.                                                                                                                  |
| Queue removal/link        | Repository/PR/event identity, removal reason/time, tested commit, linked jobs/incidents and attribution confidence.                                                                                                                                            |

Keep agent host separate from test execution host: a Linux Buildkite agent may schedule a Mac remote action. Host class includes execution OS, architecture, local/remote strategy and relevant toolchain/configuration; worker identity is nullable. Unknown remote host stays unknown rather than inheriting the agent's name.

Bazel's [BEP schema](https://github.com/bazelbuild/bazel/blob/master/src/main/java/com/google/devtools/build/lib/buildeventstream/proto/build_event_stream.proto) distinguishes local-cache results, `executionInfo.cachedRemotely`, optional remote hostnames and run/shard/attempt identities. Exclude both local and remote cache replays from fresh-execution numerators and denominators; display their counts as coverage. Verify the adapter against the repository's pinned Bazel version. Keep all caches enabled; never rerun CI merely to manufacture samples.

**Per-case denominators must be observed.** Collect passed, failed and skipped case outcomes from complete JUnit, Rust libtest or XCTest/Swift Testing output. Do not infer that every case ran because its target executed: filters, shards, early crashes and ignored cases invalidate that assumption. If the framework exposes only a wrapper case or truncated output, retain target-level evidence with unknown case coverage. An unnamed hang/crash gets an explicit target-level incident, not an invented test name.

For a comparable case/configuration/host slice, let `N` be distinct observed first executions in the rolling window, `F` first executions that fail, `R` those whose same case subsequently passes in the configured retry sequence, and `H` those ending in a known final failure. Report `F/N`, `R/N` and `H/N`, plus counts and completeness. Track paired two-attempt failures separately from single-attempt failures. If different cases fail on attempts one and two, do not label either case “failed both” without its own outcomes. Unknown retry completion remains unresolved rather than entering `R` or `H`.

Retries are not additional first-execution samples. Preserve manual job retries/rebuild relationships, but collapse their original-build family for action count floors so repeated retries cannot manufacture evidence. Stress-test runs remain a separate validation cohort. At target/cluster level, use the union of affected executions rather than summing case failures; a target failing five cases in one build counts once.

Normalize ordinary and queue builds of the same PR to one branch key. Treat main/integrity as one lineage, not a new branch per build. Require failing evidence on at least two distinct PR/branch lineages for automatic filing; main is supporting evidence, not an extra PR. Shared failing ancestry is not independent evidence simply because branch names differ.

Use indexed time/identity columns, hourly rollups plus raw boundary events for an exact rolling window, and bounded detail queries. Keep raw execution records for 30 days, hourly aggregate history for 90 days, and compact incident/fix identity indefinitely; pin evidence excerpts referenced by open repairs. Proposed limits require storage measurements on realistic fixtures. Register recurring reads in `tools/boss/engine/work-db/src/tests/sweep_read_budget_tests.rs`; follow the page-read discipline in [Work DB read volume](../work-db-read-volume.md). Use separate uniquely named UTC migrations with `legacy_version: None`, as described in [Database migrations](../database-migrations.md).

## Classification: flake, break or infrastructure

Classification retains independent facts rather than applying a whole-job veto that could hide a real test failure beside an infrastructure fault.

| Evidence                                                                                               | Classification/action                                                                                                                                                                   |
| ------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Same named case fails then passes on a fresh retry at the same tested inputs                           | Strong nondeterminism evidence. Still check default-branch relevance and host incident overlap before filing.                                                                           |
| Matching signature on unrelated branches, with a fresh pass at the same inputs/platform                | Probable flake. A pass on a later changed commit alone is insufficient.                                                                                                                 |
| Repeated failure on main with no comparable passing witness                                            | Suspected main regression; alert immediately and retain the commit window. Cross-branch propagation can be one deterministic bad commit. Do not file a flaky-test repair automatically. |
| Failure confined to one PR or introduced only by unmerged code                                         | Keep in the existing per-PR CI path. Even pass-on-retry can be a race introduced by that PR.                                                                                            |
| Remote-execution Exit 34 with matching backend diagnostics; structured agent loss; setup-stage failure | Infrastructure occurrence, grouped by class and affected host/platform. Exclude unexecuted tests from case rates. Preserve independent completed test results.                          |
| rustc killed with SIGKILL/137                                                                          | Suspected resource/termination incident until cgroup/OOM or equivalent diagnostics confirm OOM; signal alone is not proof.                                                              |
| Clippy deadline or correlated test timeouts                                                            | Capacity/performance suspect. Correlate queue time, host load and other targets; retain possible code-performance regression or shared-test deadlock.                                   |
| Missing, truncated or contradictory evidence                                                           | Unknown; visible for inspection, with no automatic root-cause fix dispatch.                                                                                                             |

Host concentration is a lead, not proof: flag a host suspect when at least 80% of four or more failures occur there, then compare failures per execution against peer hosts running the same configuration. Unequal scheduling can produce the same concentration. Only affirmative infrastructure evidence reclassifies a case; otherwise hold automatic action and surface the uncertainty.

A flake repair against main requires a matching failure on main, or equivalent target-input evidence on multiple queue builds excluding changes introduced by the queued PRs. At least one comparable fresh pass is required for nondeterminism. Without that evidence, observe the candidate; do not send a worker to fix code absent from its base.

## Thresholds and calibration

Evaluate an exact rolling **seven-day window**, per case/cluster and per comparable host/configuration cohort. Common gates: `N >= 20`, complete-enough telemetry to calculate the stated rate, a fresh passing witness, default-branch relevance, no unresolved infrastructure attribution, and failures on distinct branch lineages. Both a rate and count floor must hold.

| Rule                                | Proposed threshold                                                                     | Branch floor                                                 |
| ----------------------------------- | -------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| Build-breaking intermittent failure | `H/N >= 0.5%` and at least three distinct original-build families with final failures  | At least two failing PR/branch lineages                      |
| Pass-on-retry warning               | `R/N >= 2%` and at least five distinct original-build families with recovered failures | At least three failing PR/branch lineages                    |
| Queue priority                      | At least two confirmed ejections on distinct PRs in the window                         | Raises priority only after a rate rule and common gates pass |

These are initial policy values, not statistically fitted cutoffs. Seven days avoids a quiet day's disappearance while reacting sooner than a monthly sweep. The reported target counts scale to roughly 6.1–14.9 failing builds per week if uniform; a three-build floor would retain that order of frequency while filtering isolated events. At a **hypothetical** 700 executions/week, six failures mean 0.86%; at 2,000 they mean 0.30%, below the suggested 0.5% floor. Per-case splitting and unknown host coverage further change eligibility. The baseline cannot determine actual recall.

The recovery rule watches failures hidden by existing retries. Under an illustrative independent-attempt model with failure probability 4%, recovered failures occur in 3.84% of runs and double failures in 0.16%. Correlated retries invalidate that model, so measure both outcomes instead of inferring one from the other. The branch floor reduces PR-local noise; it does not prove independence or flakiness.

For low-volume tests, offer a 30-day inspection view and aggregate evidence without silently waiving the denominator or branch gates. Missing case coverage permits target-level ranking, not a fabricated per-case rate. Urgent queue blockage remains visible through normal CI and incident alerts even when automatic repair thresholds are unmet.

**Calibration before activation:** run at least 14 days in observation mode. Replay whatever portion of the December window has usable artifacts, reporting coverage explicitly; manually label all proposed filings and a sample of rejected candidates, with emphasis on deterministic main breaks and infrastructure overlap. Report candidate count, false-positive causes, detection delay, duplicate suppression and queue-attribution coverage. Tune thresholds in reviewed configuration. Require no known deterministic-break/infra false filings in the reviewed candidates before activation; extend burn-in when evidence is sparse.

## Automatic action and lifecycle

### Grouping and deduplication

Start with one active repair per Bazel target. Within it, retain case-level rates and signatures; a shared module name alone is not a root cause. Split into separately dispatchable clusters only when evidence identifies independent causes and non-overlapping fix scope. Across targets, merge incidents only with a shared fixture/failure signature or confirmed infrastructure cause, retaining aliases so subsequent sightings still dedupe.

In one transaction, recheck freshness, thresholds and caps, claim the cluster generation, and create/link work through the existing task lifecycle. Check:

1. Exact active cluster/target ownership, including queued, running, blocked and in-review items.
2. Existing open manual and automation work using normalized targets, evidence and the reusable fingerprint comparison. Attach evidence to a confirmed match; treat a weak match as a visible hold, not an automatic destructive merge.
3. Recently merged fixes and post-fix ancestry. Keep a durable target/signature-to-fix ledger, not just a title cooldown.

A task marked done is not proof of a fix. Record the merged PR and exact fix commit, then count recurrence only on tested commits containing that fix. Use ancestry, including the actual merge-group commit, not build time or a “created after merge” assumption. Old PRs still failing on old code remain historical. Unknown ancestry remains unknown.

Lifecycle: `observing → eligible/held → filed → fix merged/monitoring → resolved`. A recurrence after the fix that again meets the gates creates a linked regression item citing the earlier PR. Require seven days and at least 20 comparable clean post-fix executions before calling it resolved; low traffic stays monitoring. Two failed repair generations or two post-fix regressions in 30 days stop further automatic dispatch and raise one associated attention. An archived/dismissed incident gets a seven-day cooldown and an explicit reason; collection continues.

### Repair brief

Every automatically filed item carries:

- Target, named cases, normalized signatures and exact classification; first/last seen; window, host/configuration, numerator/denominator, branch counts and coverage caveats.
- A representative failure, a passing witness, up to five build/job URLs, tested SHAs, attempt statuses, host breakdown, relevant stack/assertion excerpts and confirmed versus ambiguous ejections.
- Existing item/fix links, why this is new or regressed, evidence that the affected code exists on main, and the reason this cluster is considered one repair.
- A root-cause requirement: **no added retries, `flaky = True`, skips, deletion, quarantine, weakened assertions, arbitrary sleeps, cache bypasses or timeout inflation to hide the failure.**
- Meaningful verification: deterministic regression coverage where possible, affected Bazel targets and representative platforms, and repeat counts with denominators. A bounded `bazel test --remote_download_outputs=minimal --runs_per_test=30 <target>` experiment can supplement a targeted test; keep caches enabled and disclose cached results. Thirty passes do not prove a rare race is gone.
- Normal review and required checks. Detector classification never changes a check conclusion, grants a merge exception, or substitutes for the existing CI-failure path.

### Admission and cost guardrails

| Guardrail            | Proposed initial setting                                                                                                                                                                                                                                                                |
| -------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Open work            | Three detector repair items total, including queued/blocked/in-review items; additional candidates remain visible without creating work.                                                                                                                                                |
| Dispatch concurrency | Two detector repair executions; use the automation pool and existing pause behavior, with descendant provenance preserved.                                                                                                                                                              |
| Creation rate        | One item per pass, at most two per rolling 24 hours across tests and automatically authorized infrastructure investigations.                                                                                                                                                            |
| Usage admission      | 100 million reported tokens per rolling 24 hours across detector work and all descendant CI/review work, plus a 25-million-token reservation per admitted live execution. Reconcile reservations as usage arrives; hold new dispatch when usage is stale or the allowance is exhausted. |
| Incident storm       | Eight distinct targets newly failing in 30 minutes on one execution platform holds new per-target filings and raises one correlated incident for classification. It does not declare all eight failures infrastructure.                                                                 |
| Kill switches        | Independent observe/file/dispatch controls. Pausing automation stops detector dispatch; ingestion and incident visibility continue.                                                                                                                                                     |

The usage figure is deliberately a conservative admission limit using the same input/output/cache notion as the existing alarm, not dollars or a guaranteed hard spend cap. In-flight work can overshoot; display that fact and do not abruptly terminate a worker. Check the allowance again at dispatch so queued work cannot evade it, and include revisions and reviews to prevent accounting escape. A strict monetary cap would require a separate enforceable budget facility and approved pricing semantics.

Extend dispatch's typed origin/provenance rules; do not fabricate a cron automation row or rely on string matching alone. This integration must also preserve automation review/merge policy. Candidate priority is confirmed queue disruption, final-failure rate, then oldest eligible incident; caps never discard evidence.

## Infrastructure routing

Maintain one incident per repository, exit/stage class and affected execution platform, with host drill-down. Begin an acute alert at three matching failed jobs on at least two builds within 30 minutes, or two consecutive setup failures on one host. Link actual diagnostics and the relevant existing runbook; do not ask repair workers to restart production services or mutate host settings.

Surface acute incidents in CI Health and a deduplicated notification/banner. Reuse attention groups only with a configured CI-maintenance project or linked investigation task, since the current association requirement rules out a free-floating product group. Extending the engine-health banner to CI incidents requires an explicit category; do not imply the Boss engine itself is unhealthy.

After five matching failures across two days, propose one infrastructure investigation per class if no matching open work exists. Default to notification and an actionable proposal for host/service problems; automatically dispatch only repository-owned infrastructure classes explicitly enabled by the repo owner, under the same caps. Remote-execution availability, confirmed memory exhaustion and setup failures must not fan out into one task per affected test. Repo configuration/tooling fixes discovered by such an investigation can still be valid code changes.

Resolve an acute incident only after three fresh successful comparable jobs with no matching fault. Silence, an offline host or missing credentials changes its state to stale, not recovered. Preserve any unresolved chronic investigation and incident history.

## macOS visibility and coverage gaps

Add **Window → CI Health**, following the existing Metrics/Token Usage secondary-window pattern. Use engine-computed, paginated rows and series over read RPCs; keep grouping, rates and policy decisions out of SwiftUI.

- **Top tests:** target → case/cluster rows with first-attempt and final failure rates, pass-on-retry counts, sample size, branch count, host class, first/last seen, confirmed ejections and linked repair state. Filters: repository, pipeline, branch kind, host, 24 hours/7 days/30 days.
- **Trend:** daily executed failures and rates with denominators, pipeline coverage, confirmed/ambiguous queue ejections, fix markers and recurrence. A cache-only or no-data interval is a gap, not 0% failure.
- **Infrastructure:** classes and affected hosts, job failure rates, active/stale/recovered state and linked investigations. Keep these distinct from test flake rankings.
- **Inspector and controls:** sample builds, attempt/stack evidence, prior fixes, why a threshold did or did not fire, cap usage and pause state; links to the existing task/PR UI. Filing controls must use the same guarded engine path as automatic creation.
- **Health footer:** last successful poll, oldest pending evidence, coverage start, unsupported/missing reports, unknown-host share, attribution coverage and observation-only/paused state. Inline errors rather than modal status dialogs.

For `mac-app-build`, add separate invocation IDs/BEP files to both app and installer tests and run report publication on failure. Preserve existing single-attempt behavior: multi-build fresh pass/fail witnesses can detect nondeterminism without hiding red builds. Implement complete pass/fail/skip extraction for XCTest and any Swift Testing output used by these targets; preserve unnamed crashes/timeouts as target evidence. Reporter-only parsing is preferable where output is complete; change the test runner only if structured case coverage cannot otherwise be made reliable.

Apply the same reporting contract to the integrity pipeline, recording skipped/not-reached phases. Retain its current retry policy too. Do not consolidate commands or change scheduling just to obtain telemetry. A future retry-policy change is separate from detection and must not be presented as a flaky-test fix.

Validate UI fixtures for no data, stale collection, partial case coverage, cap-held candidates, host incidents, merged fixes and recurrence. Capture the real isolated macOS view for wide/narrow layouts and accessibility review when that implementation lands.

## Separately reviewable implementation changes

The following are proposals only; none is filed or implemented here. File estimates include tests and build wiring and must be checked before each implementation. Each change stays below the repository's 30-file limit; if discovery changes that, split by capability.

| Order | Change and expected footprint                                                                                                                                     | Acceptance evidence                                                                                                                                                            | Depends on |
| ----- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------- |
| 1     | **Reporter contract and case coverage** (medium, 4–8 files): reporter, fixtures/Bazel test target, existing bazel-build-test integration. Preserve legacy fields. | Pass/fail/retry, differing failed cases across attempts, local/remote cache replay, filtering, sharding, truncation and reporter-error fixtures.                               | None       |
| 2     | **macOS and integrity reporting** (medium, 5–10 files): their scripts/artifact declarations; parser or minimal runner support as required.                        | Failed and passing real-format XCTest/Swift fixtures; both invocations identifiable; failure exit preserved; no retry policy change.                                           | 1          |
| 3     | **CI history provider and pure evaluator** (large, 8–14 files): extend CI reader; small evaluation crate with minimal Bazel visibility.                           | Pagination/retry-job/artifact fixtures; branch normalization; host attribution; deterministic break versus flake; rate-boundary tests. No live credentials in tests.           | 1          |
| 4     | **Persistence and observation sweep** (large, 10–18 files): unique UTC migration, ingestion/outbox/rollup APIs, engine loop and queue-event integration.          | Restart/idempotence, late artifacts, offline catch-up, partial backfill, retention, ancestry and read-budget tests. No task creation enabled.                                  | 3          |
| 5     | **Report RPCs** (medium, 6–12 files): bounded rows/series/detail contracts and handlers using established read admission.                                         | Pagination, missing/zero denominators, confidence, freshness and realistic read/latency measurements.                                                                          | 4          |
| 6     | **CI Health macOS window** (large, 8–15 files): menu/window, models, table/charts/inspector and capture fixtures.                                                 | UI fixtures and isolated screenshots; rate/coverage presentation and navigation verified.                                                                                      | 5          |
| 7     | **Guarded filing and provenance** (large, 10–18 files): transactional dedupe/create, origin-aware dispatch/pause, reservations and recurrence linkage.            | Crash-after-create replay, manual-work dedupe, simultaneous admission, descendant accounting, stale data, cooldown and merged-fix ancestry tests. Filing/dispatch default off. | 4–6        |
| 8     | **Infrastructure attention routing and activation** (medium, 6–12 files): associated incidents/proposals, storm holds, recovery and documented settings.          | Mixed infra/test failures, unknown SIGKILL, alert dedupe, silence versus recovery, and reviewed burn-in results.                                                               | 2, 6, 7    |

Land each dependency on main before building on it. Reporter changes provide telemetry on deploy; observation surfaces still require engine-host read credentials and pipeline configuration. Filing ships inert until the repo owner enables it after burn-in, configures the maintenance association and approves the admission policy. Automatic merges, retries, quarantine and changes to existing CI remediation budgets are outside this plan.

## Open decisions before activation

The design uses conservative defaults so these decisions do not block the investigation. They are product choices for activating the later implementation:

1. **Operating availability:** accept engine-hosted polling with visible catch-up after downtime (recommended), or fund an always-on scheduled collector with a durable handoff. The latter adds an operational service and credential boundary.
2. **Automatic-work allowance:** adopt the proposed rates, two daily filings, two concurrent repairs and 100-million-token admission allowance initially (recommended), then adjust using burn-in precision and observed usage. This is not a measured cost estimate or hard billing ceiling.
3. **Infrastructure authority:** keep host/service incidents as notifications and proposed investigations (recommended); explicitly enumerate any repository-owned classes allowed to run automatically and select their maintenance project association.
4. **Activation evidence:** approve automatic filing only after the macOS view, complete case/host coverage for eligible candidates, and the 14-day review show acceptable precision. Sparse or partial telemetry should extend observation rather than weaken the gates.

Retry counts and merge policy need no new decision for this design: keep the existing policies. The first implementation should make collection and evidence trustworthy before increasing automation.
