# Independently compiled Boss tests need shared fixture libraries and smaller production owners

- Date: 2026-12-15.
- Status: implemented; ordinary-CI acceptance is measured with unmet criteria recorded in the [acceptance report](../investigations/engine-crate-split-acceptance.md).
- Source inspected: `bd49b194`, with 310 app Rust files and 469 runtime Rust files; final acceptance source `aaafb55cab463fb8eb062f92c7ca0d099834b4bd`.
- Related: [original engine extraction](split-engine-core-for-build-incrementality.md), [credential dependency cuts](shorten-the-boss-engine-s-rust-build-critical-path.md), and [native test sharding](../../../../docs/investigations/rust-test-sharding-engine-lib-test.md).

The central bet is that separately compiled test suites, sharing compiled fixtures rather than production source, will reduce both the longest Rust action and repeated compiler work. Library extraction is also necessary: replacing a large test action with a long production-library → fixture → test chain would merely move the bottleneck.

## Verdict

Split the public-behavior suites first, extract narrowly owned runtime and app libraries alongside that work, and retain private tests with their implementation owners. ~~Introduce a failing source-ownership and size ratchet before the migration, not a warning after it.~~ **Superseded (2026-12-18):** the repo owner dropped the compilation-ownership growth-budget check; do not add a ratchet, ceilings, or a replacement guard. Keep the existing cache, compiler settings, sandbox, native execution shards, and credential boundaries.

**Implementation update (2026-12-31):** the suite/library migrations landed. The proposed ownership/growth-budget guard did not land and was dropped by repo-owner decision on 2026-12-18; no ceilings or replacement guard exist. Ordinary-CI acceptance is measured in the [acceptance report](../investigations/engine-crate-split-acceptance.md). The broad 100-job cohort misses the 8/18-minute targets. The owner-approved shortened final sample, after excluding two jobs whose built trees still contain the pre-#5762 teardown adapters, is four Linux WorkDb/protocol jobs and is directionally better but insufficient. Residual compilation owners in that eligible sample (Linux `k8-fastbuild` Rustc, successful misses n=3) are `app:app_test` 97.140 s median / 109.983 s p90, `core:engine_lib_test` 89.685 / 108.807 s, `work-db:work_db_test` 79.248 / 98.820 s, and `app:app_test_support` 64.539 / 75.485 s. No further ownership cut is currently planned. WorkDb/protocol remains the residual _edit class_; those four targets are the residual _compilation owners_.

Move each crate's and test suite's sources into that crate's own folder in the same PR that creates it. Compilation ownership is the cache boundary, and a predictable source layout is the ownership boundary: do not leave files in the old tree and compile them through filegroups, `#[path]`, `include!`, or `exclude` lists. A mechanical file move may exceed the changed-file limit; record `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` in the row. Content changes beyond the move go in their own PR.

## Goals

- Reduce PR `bazel-build-test` elapsed time and total uncached compiler work by compiling independent suites and libraries in parallel.
- Stop a test-only edit from changing production Rustc inputs; stop a focused library edit from rebuilding unrelated sibling libraries.
- Reduce the cost of unavoidable WorkDb/protocol invalidation without claiming those real dependencies can all disappear.
- Preserve test membership, assertions, platform coverage, jj compatibility twins, fixture behavior, transaction boundaries, and engine behavior.
- ~~Enforce a continuing bound on compilation units so new capabilities cannot silently accumulate in app/runtime again.~~ Dropped by repo-owner decision on 2026-12-18; no budget check or ceilings were created.

## Non-goals

- Executor capacity, worker concurrency, compiler flags, cache policy, or the separately owned scale-test compile removal.
- Redesigning WorkDb, replacing the RPC protocol, splitting every existing engine crate, or optimizing test execution by removing tests.
- A filesystem cleanup or a generic service framework. Existing leaf crates and dependency-injection contracts remain the first choice.
- Duplicating the separately filed worker-facing modularity-guidance change. The CI-guard task links that guidance to this design once it is present.

## Evidence and baseline method

### Observed baseline and limits

The December 15 measurement supplied with the project covers 12,466 Buildkite jobs and execution logs from 190 sampled PR jobs. It reports the following; these are supplied measurements, not a newly reproduced census in this design run.

| Measure                              |              Earlier window |            December 14–15 |
| ------------------------------------ | --------------------------: | ------------------------: |
| PR job p50                           | 4.3 min, week of November 9 |                  11.4 min |
| PR job p90                           | 6.5 min, week of November 9 |                  24.7 min |
| Linux `app` Rustc median             |   27 s, week of November 23 |                      94 s |
| Linux `app_test` Rustc median        |                        65 s |                     192 s |
| Linux `engine_lib_test` Rustc median |                        53 s |                     169 s |
| Large-action miss incidence          |                           — | 70–76% of sampled PR jobs |

Quiet-load `app_test` still takes 84–159 seconds, versus 50–65 seconds in November. Source growth is independently visible: a physical-line census of this checkout finds **188,842 app lines** and **281,351 runtime lines**. The reported 60%/67% test shares come from the earlier syntax-aware census; filename matching is not an updated measurement of those shares.

Concrete current cohorts include 32,632 lines in 46 coordinator-test files, 11,537 lines in 23 storage-orchestration files, 7,941 lines in 19 conflict-test files, and 10,038 lines in 24 nested app proposal-test files. App's shared test module is 1,037 lines; runtime's is 300. These are physical source sizes, not a linear model of compile time.

The supplied aggregate does not contain its frozen job/artifact manifest or a numeric current critical-path distribution. Do not invent either. The first implementation investigation freezes those records before any migration and records source membership, privacy requirements, and compiler times. It validates the selected test-split architecture and compares the ranking of the proposed library cuts; it does not reopen the decision to split test binaries. Missing measurements must be resolved before dependent migration PRs start.

### Repeatable collection

Use ordinary Buildkite data and the existing `.buildkite/steps/ci-execlog.sh` artifacts. No cache clearing, altered action environment, optimization change, or forced cache miss is part of the method.

1. Fix UTC start/end instants, source SHAs, and a cohort manifest. Enumerate `bk api '/pipelines/mono/builds?per_page=100&page=N'` until the start boundary; retain branch PR `bazel-build-test` jobs, including failed attempts. Exclude merge-group jobs from the full-job percentile because they deliberately skip test execution. Report Linux and Darwin separately; report the mixed PR population separately too. Freeze build number, job id, PR, commit, start/finish/state, agent platform, retry ancestry, and artifact ids. Do not select only fast or successful builds.
2. Fetch each build through `bk api /pipelines/mono/builds/BUILD`; enumerate `/pipelines/mono/builds/BUILD/jobs/JOB/artifacts?per_page=100&page=N`, and download `bazel-execlogs/**/*.bin.zst` using `bk artifacts download ARTIFACT_ID`. Save numbered build, test, and bootstrap invocations separately. The [earlier design's sample](shorten-the-boss-engine-s-rust-build-critical-path.md#reproducible-sample) documents this API and decoding path; its linked build 35312 remains readable.
3. Decode length-delimited `ExecLogEntry` records using the schema for the repository's pinned Bazel version. Expand input-set references and retain target, mnemonic, configuration/output, action digest, runner, cache result, exit status, and `metrics.execution_wall_time`, `total_time`, `queue_time`, and `start_time`. Separate Rustc from Clippy and link-only work by actual mnemonic/command, not a guessed target-name suffix. Signed protobuf durations must remain signed.
4. For successful **uncached** actions compute execution p50/p90 and sample counts per configured action family. Cache-hit records can contain old execution metrics: exclude those metrics from timing distributions. Separately report failures and retries. Sum uncached execution durations as compiler worker-seconds, explicitly not CPU time; use measured CPU metrics only when the backend actually supplies them.
5. Report two cache measures: observed remote/disk spawn hit fraction `hits / (hits + misses)`, and job miss incidence `jobs with an observed miss / eligible jobs`. Record absent actions as unknown unless action-cache/profile evidence establishes reuse. Report coverage and unknown counts; 24–30% is not a justified cache-hit rate merely because misses occur on 70–76% of jobs. Preserve equal-digest executions as observations requiring explanation, not proof of source invalidation.
6. Read Bazel's elapsed/critical-path summary for each invocation from the job log. Preserve gzip JSON profiles alongside execution logs where absent today, using the existing per-invocation artifact allocator. Sum `critical path component` durations within each profile and cross-check its console summary. Report build and test critical paths separately, plus job start-to-finish time; exclude pre-job Buildkite wait but retain remote waiting and setup/upload costs.
7. Reconstruct producer-output → consumer-input edges for Rust actions and compute the longest execution-weighted path, weighting cache hits zero. Label it **recorded Rust computation path**, distinct from Bazel's measured path: it excludes non-Rust work and unobserved waiting. Report both; never sum overlapping app/runtime/test durations into a wall-time saving.

Store the cohort manifest, decoder invocation/version, per-action CSV, missing-data counts, and results with a durable investigation report or linked CI artifact. A future worker must be able to rerun the report on that manifest, rather than repeating a moving “latest jobs” query. The same collector is used after extraction; a fixture-only simulation cannot establish the integration result.

### What changed since the earlier designs

The credential design rejected a wholesale test move **for a native leaf edit**. It correctly found that equal action keys could have radically different wall times and that waits were not rustc work. Its small dependency cuts remain valuable and must continue passing `credential_compile_boundary_test`.

Today's question covers the common WorkDb/protocol edit classes, larger compilation units, and elevated execution times even at quiet load. The earlier sample associated WorkDb edits with 44/100 PRs and protocol edits with 23/100; those overlapping associations are exposure evidence, not an additive causal attribution. Small credential cuts cannot reduce repeated front-end work on those paths. This design therefore selects the broader test split for a different measured workload, without retroactively claiming the credential study compared completed test-split implementations.

The original extraction created genuine boundaries: app-only edits stopped rebuilding runtime, and WorkDb/dispatch/completion/merge polling became independent crates. It did not make their consumers independent of them. In the current tree, app/runtime retain broad source globs and `rust_test(crate = ...)`, while runtime fixture aliases compile another complete library variant. Coordinator tests already exercise the extracted dispatch crate through public operations but remain inside runtime's unit binary. New features and tests have continued entering these convenient roots.

The original design required one-way dependencies but recorded no enforced aggregate crate-size ceiling or ownership ratchet. A file-size limit and worker guidance do not bound a crate containing hundreds of individually legal files. No recorded exception authorizing indefinite regrowth was found; the missing enforceable decision is itself the finding. The new guard measures compilation ownership of the files each crate compiles, so leaving sources in the old tree cannot evade it.

## Alternatives considered

| Alternative                                                                         | Checkable result and reason not selected                                                                                                                                                                                                                                                                      |
| ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Increase native shard counts                                                        | Existing sharding successfully reduced execution latency and eliminated duplicate full-crate compiles. It still produces one Rustc and one Clippy action per test binary; it cannot parallelize that front end. Retain shards where execution needs them.                                                     |
| Several filtered targets inheriting `crate = :app` or `:runtime`                    | Each target recompiles the same production source. A configured action-input census detects the duplication. This recreates the failure that native sharding previously fixed.                                                                                                                                |
| External tests only, with all libraries unchanged                                   | Removes repeated test bodies and isolates test edits, but app's 94-second production action and runtime's fixture variant remain predecessors. It is a useful first landing, not the complete design.                                                                                                         |
| Wholesale directory cleanup as a separate campaign                                  | File moves belong in the same PR as the crate or suite that compiles them. A separate rename-everything PR is not this design.                                                                                                                                                                                |
| Introduce one universal engine-service interface or split all WorkDb/protocol types | High-fanout contracts would still invalidate consumers, while broad interface and transaction changes exceed this build-focused scope. Existing narrow credential, publisher, runner, and host contracts are good precedent precisely because their implementations are separate and their consumers bounded. |
| Enforce only action wall-time thresholds                                            | Queueing and host load can fail an unrelated PR, while cache hits can conceal a growing crate. Timing remains an acceptance metric; a deterministic source/ownership test provides the continuing merge gate.                                                                                                 |

## Chosen approach

### Compilation ownership and fixture identity

Add independent `rust_test(srcs = ..., crate_root = ..., deps = [...])` targets. A suite's root contains imports and test modules, never `include!`/`#[path]` of app/runtime production roots. A suite's source files live in that suite's own folder and are reached with ordinary `mod` declarations and a plain glob over that folder. Each file has exactly one owner: remove it from the original test tree and from production `srcs` in the same PR. Do not leave files in another crate's tree behind `#[path]`, filegroups, hand-written source lists, or exclude lists. Cargo manifests describe the same roots; Bazel remains the build/test runner.

Create two **testonly ordinary libraries**: `engine-test-support` for storage/service fixtures and `app-test-support` for server/socket fixtures. Reuse `recovery-fixtures`, `test-git`, WorkDb's fixture API, execution-contract doubles, and existing `ServerStateOverrides`. Do not copy their implementations or put fixtures in a facade every production crate imports. The first consumers land in the same PR as each support boundary.

The support libraries compile once per configuration and contain no test inventory. In particular, a `testonly` library is not rustc `--test`. Shared helpers live there instead of being textually included in every suite. App support exposes an opaque test server, request dispatch/socket clients, snapshots, and deliberate injected collaborators. The test server hands out clones of the shared service handles under the names tests already use, such as `work_db`; those handles account for about 87% of the roughly 2,650 private server-state accesses in today's app tests, so most test bodies compile unchanged. Add a narrow hook only with an exercising test; do not make `ServerState` and every field public or expose SQLite connection locks.

Preserve **Rust type identity** as well as behavior. Existing runtime fixture aliases substitute WorkDb, dispatch, completion, and other feature-enabled libraries. A fixture WorkDb cannot be passed to a production variant expecting a different crate's WorkDb merely because their structs look equal. All targets in one fixture graph must use the same aliases and variant closures. Share that configuration once, with named visibility, and check it through configured action inputs.

During migration, retain the existing `runtime_test_support` rlib and permit one analogous app fixture rlib if a test hook cannot yet use the production API. They compile without `--test`, once each, not once per suite. This design does **not** claim to eliminate all feature variants: moving test helpers alone cannot do that. Move variant-specific hooks into extracted small owners when possible; measure the remaining rlib and Clippy cost explicitly. No test fixture may cause test behavior to ship in production accidentally.

Private algorithm/state-machine tests remain with their owner, especially inline tests that cannot be relocated by an import change. Extract the owning production module with those tests when that is the smaller boundary. Residual app/runtime private-test targets remain during and after v1, but lose the large external cohorts, ~~acquire enforced non-growth budgets,~~ **(superseded 2026-12-18: no budgets were created)** and must meet the final action-time target. Their existence is not credited as eliminating a production recompile. This bounded split is the chosen v1 scope; complete elimination of every private-test compile is not needed for the stated performance target.

### Test-suite shape

Start with **16 independent behavior-test crates**, plus the retained private-unit targets and unit targets of extracted libraries. These are compile groups, not sixteen new copies of the engine. Split the largest existing public cohorts first; use the ownership census to balance within each concern, not to invent more full-engine targets.

| Suite family                     | Compile groups | Existing source anchors and access                                                                                                                                                                                                |
| -------------------------------- | -------------: | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Dispatch coordinator integration |              3 | Admission in `core/tests/coordinator_admission/`; remaining workspace/recovery and launch/review still in `core/src/coordinator_tests` until those suites split. Public dispatch API; compiled fixtures in `engine-test-support`. |
| Storage orchestration            |              2 | `core/src/storage_orchestration_tests`: lifecycle/automation; review/evidence. Preserve explicit file-backed fixture seeding; no storage-private API expansion.                                                                   |
| Completion and merge integration |              1 | `completion_integration_tests`, `merge_poller_integration_tests`; real adapters with injected external services.                                                                                                                  |
| Conflict reconciliation          |              1 | `conflict_watch_tests`; expose a bounded sweep/observation seam or retain genuinely private cases in the owning unit target.                                                                                                      |
| App proposal handling            |              2 | `app/tests/proposals.rs` and nested `proposals/`: lifecycle/PR outcomes and questions/plans. Shared server fixture, real request routing.                                                                                         |
| App board and dispatch           |              1 | `board_drag_*`, `dispatch_*`, work-tree, selected-product and pause tests.                                                                                                                                                        |
| App frontend/session behavior    |              1 | `app_channel`, `session_*`, invalidation, freshness, peer and subscription behavior.                                                                                                                                              |
| App coordinator conversations    |              1 | `coordinator_*`, `coordinator_reset/`, background handoff/confinement.                                                                                                                                                            |
| App worker pane lifecycle        |              1 | `worker_pane_*`, readoption, tmux teardown, shutdown and viewer tests.                                                                                                                                                            |
| App probe and progress delivery  |              1 | `probe_*`, worker events, semantic progress, deadlines and resumed-turn activity.                                                                                                                                                 |
| App review and service RPC       |              1 | Review-guide, review drivers, PR status, credentials, attachments, engine health and other service RPC cases.                                                                                                                     |
| App policy/remaining public RPC  |              1 | Existing numbered RPC modules, flags, trust, automation payloads, task notices and other public cases not above.                                                                                                                  |

This is nine app groups and seven runtime groups. The admission investigation produces an exhaustive source-derived ownership map, including inline private items and nested modules; this table names the architecture, not a second hand-maintained test inventory. A compile group is not a PR: the breakdown lands two suite crates in one PR where they come from one test tree or share one boundary and fixtures, which edits the shared wiring once.

The breakdown is sized against the 45-changed-file PR limit and the 40-file planning target set in mono#5088. Suites move their files into their own crate folder, and later suites copy the `coordinator_admission` layout (ordinary `mod` declarations and a glob over that folder); a purely mechanical move may exceed the limit with `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` recorded in the row. Estimates count every transferred file unless a row says otherwise. If an import/privacy conversion actually exceeds the footprint, amend and revalidate the plan **before** starting that row; never assume the scheduler will split an oversized task.

Preserve module-qualified test names where practical. At every transfer, run libtest listing through `bazel test ... --test_arg=--list` on old/new revisions and compare derived identities, including ignored/platform-gated cases; record intentional prefix changes as a mapping. A count alone cannot prove preservation. Do not execute test binaries directly. Keep real socket composition tests, sandbox runfiles, deadlines, jj twins, manual live-test tags, and native sharding attached to the new owner.

### Library seams

All new owners receive explicit consumer visibility and minimal dependencies. The crate's BUILD, manifest, and sources live in that crate's folder. The owning crate root supplies explicit imports instead of a broad `pub use runtime::*`. Production source must be compiled by only that owner; compatibility re-exports in runtime/app point down to it.

| New owner             | Concrete cut and interface                                                                                                                                                                                                                     | Expected path/cache effect; validation                                                                                                                                                                                                                                                                      |
| --------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `worker-settings`     | `worker-settings/src/workspace_files.rs` and its five submodules; keep settings render/write policy with private tests. Import driver, execution-runner and ssh helpers directly.                                                              | Removes about 10k source/test lines from runtime's owning compile. Its closure should not contain WorkDb; driver/protocol edits can still affect it transitively. Runtime edits no longer rebuild its private suite. Expected 3–10 s reduction on affected runtime test execution, subject to measurement.  |
| `run-cost-capture`    | `run_cost.rs` and `run_cost/`; existing `TranscriptTail`, `cost-report` and value types. Keep WorkDb/hub lookup and persistence adapters above the parser/capture boundary.                                                                    | About 9.5k total lines in the current owner. Parser/capture actions should survive WorkDb implementation edits; persistence adapters will not. Expected 4–12 s off residual runtime test compilation and a new parallel owner action.                                                                       |
| `coordinator-usage`   | `coordinator_usage.rs`, `coordinator_usage/`; inject transcript paths and prepared usage facts instead of importing coordinator handoff/background-coordinator implementations.                                                                | About 5k lines. Reuse run-cost capture; this introduces a serial compile edge between these two small owners, so do not add their savings. Both land in one PR, so the capture interface arrives with its first consumer. DB persistence remains coupled where required. Expected 2–6 s residual reduction. |
| `live-status-runtime` | `live_status_loop.rs`, `live_status.rs`, `worker_refresh_liveness.rs`; retain broadcaster/resolver traits, inject refresh observations.                                                                                                        | Removes status processing from unrelated runtime edits. Keep driver, live-state and utility dependencies; do not promise protocol immunity. Expected 3–8 s residual reduction; check no upward runtime dependency.                                                                                          |
| `rpc-read-admission`  | `rpc-read-admission/src/read_admission.rs` plus `read_admission/diagnostics.rs` and `read_admission/tests.rs`; lane, view, and app-owned admission tests stay in app. Connection permits, deadlines and diagnostics, retaining current limits. | Small, already cohesive owner; no WorkDb dependency, protocol request classification remains an adapter if needed. Expected 1–4 s off app's compile; private contention tests no longer need the whole app.                                                                                                 |
| `rpc-session-queue`   | `session_queue.rs` owns queue/broker/sink, plus the small envelope/metric contracts it actually uses. Socket tasks stay in app.                                                                                                                | Separates queue code from WorkDb/runtime. Protocol envelope changes still rebuild it. Expected 2–6 s app reduction, with independently compiled queue tests. Preserve reply reservation, ordering and backpressure.                                                                                         |
| `rpc-reporting`       | `cost.rs`, `history.rs`, `attention_report.rs` and report-specific helpers; typed request context and response publisher instead of `Arc<ServerState>`.                                                                                        | Depends on WorkDb/report/protocol, but not runtime. These actions can compile alongside residual runtime after shared inputs; reporting edits leave sibling handlers cached. Expected 5–12 s off the app predecessor, not zero rebuilds on WorkDb edits.                                                    |
| `rpc-work-catalog`    | `products.rs`, `projects.rs`, `ideas.rs`, `dependencies.rs`, `design_docs.rs`; owned request context, publication callbacks and service handles.                                                                                               | Same parallelism opportunity for roughly 1.4k handler lines. Keep DB mutation and revision publication ordering intact. Expected 2–6 s app reduction; actual protocol consumers still invalidate.                                                                                                           |

The two handler owners need the same request context, so it lives in one small contract crate, `rpc-handler-context`, instead of being defined twice or making one handler crate depend on the other. It holds only the typed context, response publisher and publication callbacks, and must not depend on `ServerState` or runtime.

These ranges are engineering hypotheses for action execution, not measured speedups and not additive. The most certain early gain is removing the 32k coordinator-test cohort from the giant runtime test action; app test cohorts have the largest aggregate upside. Library cuts can start after the baseline and guard, independently of the suite migrations. Do not start with the strongly coupled coordinator-tmux/background-coordinator cluster: it references spawn, config, handoff and engine-control implementations and has a less bounded first cut. It is an alternative not selected for v1, not an invented deferred project row.

WorkDb and protocol are high-fanout crates. A new trait placed in a crate that still imports WorkDb does not isolate its implementation. For the two proposed storage-independent owners, acceptance requires absence of WorkDb from the **configured compile-input closure**, not merely absence of a direct Rust import. For reporting/catalog, accept the real WorkDb edge and shorten the path by removing the runtime predecessor. Do not claim protocol-only DTOs are independent of the crate defining them.

```mermaid
flowchart TD
    E[Engine facade] --> A[App composition]
    A --> R[Residual runtime]
    A --> H[Reporting and catalog handlers]
    A --> Q[Queue and read admission]
    R --> L[Settings, cost, usage, live status]
    H --> D[Storage and protocol]
    R --> D
    T[Independent app suites] --> F[Compiled app fixtures]
    F --> A
    U[Independent runtime suites] --> S[Compiled engine fixtures]
    S --> R
```

Arrows mean compile dependencies. Fixture variants use the same shape with consistent type identities. A test edit changes its suite, not the production inputs; a shared storage edit may still rebuild both test families.

### Enforced regrowth guard (historical; dropped)

> **Status update (2026-12-31):** this guard was never implemented. The repo owner dropped the compilation-ownership growth-budget check on 2026-12-18. Do not create `compilation_budgets.json`, ceilings, or a replacement guard from this section. The text below is retained only as historical design rationale.

Add a mandatory Bazel architecture test, reusing the `genquery`/compile-attribute walker precedent in `core/tests/credential_compile_boundary_test.py`. Refactor reusable graph parsing only as needed; do not build an unrelated graph framework. Feed it declared source files and graph outputs; never start nested Bazel in a hermetic test.

The first guard PR establishes measured, reviewed ceilings for the existing app/runtime production, fixture and test units. It immediately rejects increases; each extraction lowers the old owner's ceiling in the same PR. A legacy ceiling is tied to the actual source owner/closure, not just a target name, and cannot be copied to a new target. New focused production owners start with a 12k physical-line ceiling and independent behavior suites with 15k; private tests in those owners count toward a 25k combined test-compile ceiling. These starting values accommodate the inspected 9.5k cost and 10k settings cohorts, while keeping new owners far below the existing roots. Existing residual budgets are measured, not guessed from the old test percentages.

Fail the required CI check when any of these occurs:

1. An owned compilation unit exceeds its reviewed ceiling, or a changed source appears in several independent production owners. A library and its own private-unit variant are one logical owner; they still have separate compile-size reports.
2. A new test target inherits a large app/runtime root, or includes that root indirectly through `srcs`, `crate_root`, `include!`, or a module path. Merely spelling `rust_test(srcs = ...)` is not sufficient compliance.
3. A relocated test source is still declared in a production Rustc source set, a reachable source is undeclared, or an extracted implementation imports the upper app/runtime/facade. Follow actual module roots and declared graph edges. Fail when a stale glob or module declaration in the old package still lists a file that moved.
4. A covered test/source disappears from ownership during transfer, or a fixture alias graph mixes incompatible crate variants. Derive membership from real source/target graphs and libtest lists, never a hand-written count or enum inventory.

The test runs in ordinary `bazel-build-test` and integrity target sets, is not `manual`, and is independently selected by the repository check wiring when engine/build ownership changes. Wire a required external check through the existing checkleft mechanism if necessary; do not depend on an optional comment bot. Missing graph inputs, unsupported module syntax, or unresolved ownership fail closed with a diagnostic. Include mutation tests for alias hiding, a renamed large root, broadened globs, hidden `include!`, duplicate ownership and a new unregistered crate. These parser tests complement actual configured-action checks; they do not replace them.

Budget increases are reviewed architecture changes, not automatic updates to today's size. No bypass, exclusion, warning-only rollout, or percentage-only ratio can bless new growth. Keep elapsed-time targets out of this deterministic gate because cache hits and queueing make them unsuitable for every PR. The separately filed AGENTS.md/CLAUDE.md guidance states where new capabilities belong; the guard implementation updates that existing guidance to link here, without adding a second guidance task.

### Performance targets and acceptance

The v1 targets are **PR p50 ≤8 minutes and p90 ≤18 minutes**, compared with 11.4/24.7 minutes, and **largest engine Rustc action median ≤100 seconds, p90 ≤150 seconds on Linux**, with a quiet-load median target ≤75 seconds. Count every remaining production, fixture and private-test variant, not only the newly named targets. These are explicit goals, not forecasts proved by source counts; runtime's residual private suite and fixture variants are the largest risk.

For matched Linux jobs additionally target at least a 30% reduction in the measured build critical-path p50 and at least a 20% reduction in total uncached Rustc-plus-Clippy execution seconds for shared-dependency edits. Do not promise a universal tail bound under oversubscription. Report both the complete job population and a prespecified matched-load/platform cohort; missing the full-population target remains visible even if the matched cohort improves.

Use the first 100 qualifying post-migration PR jobs over at least seven days, comparing a frozen pre-migration cohort with the same inclusion rules. Record sample sizes per action; if there are fewer than 20 misses for a target, report its timing sample as insufficient instead of treating a cached run as a zero-second compile. Keep failures, retries and load strata visible. Obtain that evidence through ordinary CI, without new cache-busting edits or synthetic key changes.

**Observed acceptance (2026-12-31):** the [acceptance report](../investigations/engine-crate-split-acceptance.md) freezes a 100-job broad post-suite cohort and a four-job eligible post-final-fixture cohort (two time-window candidates excluded because their built trees still contain the `install_teardown_inner` / `seed_teardown_inner` adapters that #5762 removes). The broad cohort spans eight days and misses PR p50/p90 at 723.083/2,045.602 s. Its largest Linux Rustc median is `app:app_test` at 233.243 s. The eligible final sample is four Linux WorkDb/protocol jobs: job p50/p90 352.237/427.975 s and largest action `app:app_test` 97.140/109.983 s (n=3 misses). That sample cannot attribute the drop from the broad-column action times to the split: #5755 merged hours before #5762 and cut trait-solving work on exactly `app`, `app_test_support`, and `app_test` (median per-action −40%, −54%, −28%; [engine-app-compile-cost-2026-12-28.md](../investigations/engine-app-compile-cost-2026-12-28.md)). WorkDb/protocol worker-seconds rise 24.6% in the broad cohort. Matched Linux WorkDb/protocol strata by compiler queue-seconds tertile miss the 30% build-critical and 20% worker-seconds targets (low −15.7% / +32.4%, mid −4.5% / +16.2%, high −3.9% / +52.4%). Leaf edits drive most of the observed cache benefit. The strict sample is shorter than seven days and smaller than 100 jobs, so all unmet criteria remain explicit. No further ownership cut is currently planned.

Per-PR structural acceptance uses genuine configured `aquery` inputs plus ordinary builds/tests: a moved-test edit affects only its suite/support; a queue implementation edit does not rebuild runtime/settings; a WorkDb edit leaves proved storage-independent owners reusable; a protocol edit may invalidate legitimate consumers. Existing feature flags, credential boundaries and runtime behavior stay unchanged. Run affected tests, the full required Clippy target set, and `bin/checkleft run`; final acceptance runs `bazel test //tools/boss/engine/...` with the repository sandbox.

Clippy is part of the cost model. Every new test root adds a Clippy front end and linker work, while shared production/fixture libraries are checked once per variant. Record total actions, uncached worker-seconds, longest Clippy action and test runtime as well as Rustc. Keep aspect coverage of all suites, including existing manual-target coverage. If a split lowers one action but raises the total or creates a longer serial fixture chain, rebalance within the same behavior family; do not suppress Clippy or drop coverage.

## Risks / open questions

- **Privacy and footprint:** the complete access classification is an explicit investigation gate. Existing app tests access private `ServerState`, nested handlers and sibling helpers. A narrow test API may be more expensive than expected; the plan must be amended before an oversized conversion, not after starting it. The API design is selected here; no blanket visibility widening is authorized.
- **Residual compile cost:** private inline tests and whole-library fixture variants remain real work. Measured residual owners in the eligible four-job final sample (Linux `k8-fastbuild` Rustc, n=3 successful misses) are `app:app_test` (97.140 / 109.983 s), `core:engine_lib_test` (89.685 / 108.807 s), `work-db:work_db_test` (79.248 / 98.820 s), and `app:app_test_support` (64.539 / 75.485 s). No further ownership cut is currently planned. Renaming a surviving giant action is not success.
- **Stale old-package declarations:** after a move, a glob or module path left in the old package can recapture transferred files and compile them twice. Module-root and configured-action checks must fail when the old package still lists a moved file. Rust visibility remains narrow at crate/package boundaries; filesystem location does not grant ownership.
- **Behavioral equivalence:** preserve transaction atomicity, commit-before-publication, shutdown/cancellation, response ordering, and process isolation. A fixture that simulates routing is not equivalent to the real server. Library extractions must have exercising production callers and real composition tests in the same PR.
- **Concurrent changes:** the scale-test removal and credential project may change target names or aliases. Rebase each PR on the default branch and preserve their changes; no stacked PR or dependency on an unmerged implementation is required by this design.
- **Activation:** this design ships inert until implementation PRs land. Structural build/test extractions require no production runtime flag. If an implementation changes admission, dispatch, background activity, or external-service behavior, it has exceeded the behavior-preserving boundary and must separately satisfy the default-on engine kill-switch policy.
- **Review decision:** approve or revise the bounded v1 strategy and its quantitative targets through normal design review. There is no unresolved owner-only choice blocking publication of this design, and no questions manifest is needed.

### Scheduling by expected win

The breakdown starts with the baseline, enforced guard and exercised fixture contracts because the high-value migrations consume their outputs. Remaining entries are ordered by their projected action reduction, with the larger app action breaking ties: pane/probe and proposals first, then the rest of the coordinator tree and the other app suites, handler extraction, and the smaller owners interleaved with the remaining suite cuts. The app fixture landing may temporarily lengthen a serial path; the eight app suites it unlocks are the reason to make that investment. This is priority order, not a serial execution order.

Each row states its projected Rustc effect, bound on largest-action improvement, critical-path range and cache effect. A row that lands two crates states one range per crate. The timing ranges are planning hypotheses based on the measured parent actions and the inspected cohort sizes/access boundaries, not fitted estimates or new measurements; the baseline investigation must revise them if the actual action graph contradicts the ranking. A zero lower bound on critical-path improvement is intentional: another parallel branch may remain critical. Never add the ranges, deduct the same fixture work twice, or interpret them as predicted cache-hit percentages. WorkDb (44/100 historical PRs) and protocol (23/100) remain real invalidators for integration suites and DB-backed handlers; those cuts reduce repeated front-end work or enable parallelism. Only proved storage-independent library closures receive a WorkDb cache-isolation claim.

After `engine-test-support` lands, the remaining six runtime suites may proceed in parallel as four PRs. After `app-test-support` lands, the remaining eight app suites may proceed in parallel as five PRs. All eight library owners may start in parallel as five PRs; the dropped guard is not a prerequisite. Suite completion does not gate library extraction. The closing row joins all these branches: it reconciles final ownership and measures ordinary CI in one report.

Shared BUILD/root, fixture and budget edits are handled by non-blocking merge-order hints. They define which ready PR lands first and require the later PR to forward-port both changes preservingly; they do not make one suite wait to begin work on another. Root manifest/lockfile additions alone are incidental overlap. Effort is medium for the established suite pattern and bounded library cuts. Large is reserved for the baseline, the guard, the two fixture rows, the two widest suite rows, the two extractions that establish a new interface between crates, and the closing CI measurement.

## Proposed implementation task breakdown

The compilation-ownership growth-budget work item is dropped (not implemented). Later rows that listed it as a dependency, and any deliverable that said to lower source ceilings or record residual unit budgets, no longer apply: the owner forbade creating those checks on 2026-12-18. Suite and library rows that already landed keep their source moves; they do not grow a guard.

Breakdown size: 19 entries (18 in-scope, 1 dropped) — Sized against the 45-changed-file PR limit and 40-file planning target that mono#5088 put in place (this plan was first cut at 28 entries for the old 30-file limit and 25-file target). Nine former pairs that split one capability, or two halves of one boundary, now land as one entry each. The two fixture rows and the guard stay separate because each is a contract other rows consume and merging them would pass 1,500 changed lines. Board/dispatch, coordinator conversations, worker settings, live status, conflict reconciliation and the completion/merge adapters stay separate because they are unrelated capabilities. There are no deferred entries. With more than ten entries, the plan needs the repo owner's approval before implementation starts. Estimates count the files a new crate costs (BUILD.bazel, Cargo.toml, crate root, root Cargo.toml, Cargo.lock), shared wiring once per PR, and the transferred source files from a census of the current tree. A purely mechanical move of those files into the new crate may exceed 45; the row records `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>`. Success is measured on ordinary CI after the last migration: PR p50 at most 8 minutes and p90 at most 18 minutes (11.4 and 24.7 today), and the largest Linux engine Rustc action at a median of at most 100 seconds (about 190 today).

### Freeze compiler baseline and test ownership

Goal served: "Cut the Boss engine's CI critical path and worker CPU"; this fixes the before-picture that claim is measured against.

Freeze a reproducible Buildkite cohort and classify every app/runtime test module by owning production module, private access and fixture dependencies. Validate the chosen split and compare the proposed library-cut ranking before any migration begins. Produce exact per-suite source sets and check the estimates below against the 40-file target; amend and resubmit the plan before starting any non-mechanical row whose real footprint does not fit; a mechanical move records the file-count bypass in the row.

Projected effect: 0 seconds removed from Rustc actions and no cache-hit change. This establishes the measured critical path and invalidation baseline before claiming a gain.

Task kind: investigation

Major deliverables:

1. Replayable manifest, per-action Rustc/Clippy timings, cache coverage and measured critical paths, with queueing separated from execution.
2. Source-derived ownership/access map for the sixteen behavior suites, residual private tests and eight proposed library cuts; identify shared helpers and platform/twin membership.
3. Preserved per-invocation profiles using the existing artifact allocator and an evidence report containing reproducible commands.

Likely changed files:

- `tools/boss/docs/investigations/engine-crate-split-baseline.md`
- `tools/boss/build-analysis/BUILD.bazel`
- `tools/boss/build-analysis/collect.py`
- `tools/boss/build-analysis/report.py`
- `.buildkite/steps/ci-execlog.sh`
- `.buildkite/steps/tests/execlog_config_test.sh`
- `tools/boss/docs/designs/split-boss-engine-test-and-library-crates-for-parallel-cache-friendly-rust-builds.md`

Estimated size: ~7 files / ~1300 changed lines

Reasoning: A real gate: aggregate timings have no frozen artifact manifest today, and private access decides the reviewable boundaries. It stays separate from the guard because together they would be about 2,750 changed lines, and the guard consumes the ownership map. Files: two reports/design edits plus five collector and CI script files.

Scope: in-scope

Effort: large

Dependencies: none

### Enforce engine compilation ownership and growth budgets

**Status: dropped / not implemented.** The repo owner dropped this check on 2026-12-18. Do not create `compilation_budgets.json`, ceilings, a ratchet, or a replacement guard from this row. Later rows that still name this dependency or a "lower source ceilings" deliverable inherit that drop.

Goal served: "with a guardrail so they don't regrow" — that goal is withdrawn.

Add a required Bazel architecture check over real source ownership and compile attributes, with measured legacy ceilings that fail on growth immediately. Reuse the credential-boundary graph walker and Rust parsing precedents. Link the separately filed modularity guidance to the design when that guidance exists; do not create a duplicate guidance task.

Projected effect: 0 seconds of immediate compiler savings; the mandatory check adds a small measured validation cost. Its benefit is preventing the app/runtime action sizes and fixture fanout from regrowing. It does not change WorkDb/protocol invalidation.

Task kind: project_task

Major deliverables:

1. Required failing checks for aggregate size, duplicate ownership, broad source recapture, upward dependencies and newly inherited large-library tests, including alias/module-root evasions.
2. Source-derived inventories and parser mutation tests; no hard-coded mirror of test names.
3. Initial ratchet data and CI/checkleft wiring, plus links from the existing engine guidance.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/tests/credential_compile_boundary_test.py`
- `tools/boss/engine/core/tests/compile_graph.py`
- `tools/boss/engine/core/tests/compilation_ownership_test.py`
- `tools/boss/engine/core/tests/compilation_ownership_test.sh`
- `tools/boss/build-analysis/source_ownership.rs`
- `tools/boss/build-analysis/BUILD.bazel`
- `tools/boss/build-analysis/Cargo.toml`
- `Cargo.toml`
- `Cargo.lock`
- `CHECKS.yaml`
- `tools/boss/engine/AGENTS.md`
- `tools/boss/engine/CLAUDE.md`

Estimated size: ~14 files / ~1450 changed lines

Reasoning: One required check with its parser, data and wiring; splitting the check from its wiring would land an unenforced guard. Files: five check/graph files, one budget file, three for the source-ownership tool, root Cargo.toml and Cargo.lock, CHECKS.yaml and two guidance files.

Scope: dropped

Effort: large

Dependencies: Freeze compiler baseline and test ownership

### Share engine fixtures and split coordinator admission tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly". This is the first runtime test crate and the fixture library every later runtime suite needs.

Create a testonly `engine-test-support` rlib from the current 300-line support module and the common coordinator fixture. Establish one consistent fixture-alias graph and exercise it at once with the coordinator admission suite: pools, overflow, focus mode, pause gates, progression pool, claimed dispatch, launch during dispatch, lease-pending occupancy and the rebase hold (14 files, about 8,900 lines). Leave production sources out of the suite root and remove the transferred test inputs from runtime in this PR.

Projected effect: remove 12–20 seconds from engine_lib_test execution for the admission cohort; the largest-action improvement is at most that range and the build critical-path saving is 0–20 seconds depending on which branch is critical. Admission-test edits stop invalidating runtime; WorkDb/protocol edits still reach the fixture graph.

Task kind: project_task

Major deliverables:

1. Compiled shared engine fixtures with one fixture-alias graph, and an independent coordinator_admission suite that exercises them.
2. Old/new libtest name parity, jj-twin wiring, Clippy coverage and a reduced runtime source ceiling.

Likely changed files:

- `tools/boss/engine/engine-test-support/BUILD.bazel`
- `tools/boss/engine/engine-test-support/Cargo.toml`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/test_support.rs`
- `tools/boss/engine/core/tests/coordinator_admission/main.rs`
- `tools/boss/engine/core/tests/coordinator_admission/**/*.rs` (~14 files)
- `tools/boss/engine/core/src/coordinator_tests/helpers.rs`
- `tools/boss/engine/core/src/coordinator_tests/mod.rs`

Estimated size: ~29 files / ~1400 changed lines

Reasoning: Files: the `engine-test-support` crate, the `core/tests/coordinator_admission/` suite target (`main.rs` crate root and all 14 transferred test files, built by `coordinator_admission_test` in `core/BUILD.bazel`), plus old-package wiring. Estimates count every transferred file. Six pool, pause and launch-gate files join the original eight because they test admission, which also lets the rest of the coordinator tree land in one later PR.

Scope: in-scope

Effort: large

Dependencies: Enforce engine compilation ownership and growth budgets (dropped; do not wait on it)

### Share app fixtures and split frontend session tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly". This is the first app test crate and the fixture library the other eight app suites need.

Create `app-test-support` with an opaque server fixture, production request routing, explicit collaborator injection and snapshots, reusing ServerStateOverrides and the existing helpers. Hand tests clones of the shared service handles under the names they already use (`work_db`, `live_worker_states`, `execution_coordinator` and so on). Those Arc handles account for about 87% of the roughly 2,650 private server-state accesses in the app tests, so most test bodies then compile unchanged. Do not make ServerState or its other fields public, or expose SQLite connection locks. The frontend/session cohort (8 files) exercises this API in the same PR. If necessary create one non-test app fixture rlib using the existing runtime fixture identity; never one full-library compile per suite.

Projected effect: remove 8–15 seconds of frontend/session test bodies from app_test. The shared app fixture rlib may initially add a 0–15-second serial cost, so this landing can range from a 15-second critical-path regression to a 15-second saving; it is justified by the eight suites it unlocks. Session-test-only edits stop invalidating production app; WorkDb/protocol edits still reach fixtures.

Prerequisite consumed: `engine-test-support` fixture constructors and consistent runtime/WorkDb aliases.

Task kind: project_task

Major deliverables:

1. Compiled app fixtures with a narrow test-server API and consistent fixture aliases.
2. An independent frontend_session suite using the real routing and socket paths, with test names, runfiles and shards preserved and app source inputs reduced.

Likely changed files:

- `tools/boss/engine/app-test-support/BUILD.bazel`
- `tools/boss/engine/app-test-support/Cargo.toml`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app-test-support/src/server.rs`
- `tools/boss/engine/frontend-session/BUILD.bazel`
- `tools/boss/engine/frontend-session/Cargo.toml`
- `tools/boss/engine/frontend-session/src/lib.rs`
- `tools/boss/engine/frontend-session/src/**/*.rs` (~8 files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/core/runtime.bzl`

Estimated size: ~24 files / ~1450 changed lines

Reasoning: Files: the `app-test-support` crate, the `frontend-session` suite crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all eight transferred session test files), plus old-package wiring. Estimates count every transferred file. It stays separate from the engine fixtures: the two fixture libraries together are about 2,850 changed lines and each is a contract other rows consume.

Scope: in-scope

Effort: large

Dependencies: Share engine fixtures and split coordinator admission tests

### Split app worker pane and probe tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move the tests for how the app runs a worker pane and talks to the worker in it out of app_test, as two suite crates in one PR. `worker_pane_lifecycle` (18 files) covers interaction, lifecycle, reattach, readoption, teardown, viewer, reaping and shutdown. `probe_progress` (14 files) covers probe delivery, interruption, deadlines, resumed turns and semantic progress. Compile the shared tmux doubles and probe helpers once in `app-test-support`; preserve the real process-isolation and runfiles boundaries. Move the files into the new crate's folder, compile them against the shared test API, keep genuinely private cases with their owner, and preserve real request routing.

Projected effect: remove 12–22 seconds (pane) and 10–20 seconds (probe) from app_test execution, with 0–22 seconds off the critical path from the pane suite alone. Edits to either suite become suite-local; WorkDb/protocol and shared fixture edits keep their real fanout.

Prerequisite consumed: `app-test-support` and its test-server API from "Share app fixtures and split frontend session tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent worker_pane_lifecycle and probe_progress suite crates.
2. Shared tmux and probe helpers compiled once as fixtures, adding only hooks these suites exercise.
3. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/worker-pane-lifecycle/BUILD.bazel`
- `tools/boss/engine/worker-pane-lifecycle/Cargo.toml`
- `tools/boss/engine/worker-pane-lifecycle/src/lib.rs`
- `tools/boss/engine/worker-pane-lifecycle/src/**/*.rs` (~18 files)
- `tools/boss/engine/probe-progress/BUILD.bazel`
- `tools/boss/engine/probe-progress/Cargo.toml`
- `tools/boss/engine/probe-progress/src/lib.rs`
- `tools/boss/engine/probe-progress/src/**/*.rs` (~14 files)
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`

Estimated size: ~44 files / ~1250 changed lines

Reasoning: Merged because both suites cover one worker-pane boundary and share tmux and slot fixtures; landing them apart edits the same shared wiring twice. Files: two suite crates (`BUILD.bazel`, `Cargo.toml`, crate root, and every transferred test file) plus old-package wiring. Estimates count every transferred file. This is a mechanical move of those suites into their crate folders; record `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: worker pane lifecycle and probe progress test suites`.

Scope: in-scope

Effort: large

Dependencies: Share app fixtures and split frontend session tests

### Split app proposal tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move all worker-proposal handling tests out of app_test, as two suite crates in one PR. `proposal_lifecycle` (15 files) covers submission, terminal outcomes, PR publication, no-op declarations and review loops. `proposal_questions` (21 files) covers questions, prerequisites, decisions, gatekeeper cases and project plans, including the nested regression modules. They stay two compile groups because together they are about 21,000 lines, over the 15,000-line suite ceiling. Move the files into the new crate's folder, compile them against the shared test API, keep genuinely private cases with their owner, and preserve real request routing.

Projected effect: remove 10–20 seconds (lifecycle) and 10–18 seconds (questions and plans) from app_test execution, with 0–20 seconds off the critical path from the lifecycle suite alone. Proposal-test edits no longer recompile production app or sibling suites; WorkDb/protocol invalidation is unchanged.

Prerequisite consumed: `app-test-support` and its test-server API from "Share app fixtures and split frontend session tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent proposal_lifecycle and proposal_questions suite crates over the real proposal handler.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/proposal-lifecycle/BUILD.bazel`
- `tools/boss/engine/proposal-lifecycle/Cargo.toml`
- `tools/boss/engine/proposal-lifecycle/src/lib.rs`
- `tools/boss/engine/proposal-lifecycle/src/**/*.rs` (~15 files)
- `tools/boss/engine/proposal-questions/BUILD.bazel`
- `tools/boss/engine/proposal-questions/Cargo.toml`
- `tools/boss/engine/proposal-questions/src/lib.rs`
- `tools/boss/engine/proposal-questions/src/**/*.rs` (~21 files)
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`

Estimated size: ~44 files / ~950 changed lines

Reasoning: Merged because both suites come from one proposal test tree and were separate rows only to fit the old 25-file target. Files: two suite crates (`BUILD.bazel`, `Cargo.toml`, crate root, and all 36 transferred test files) plus old-package wiring. Estimates count every transferred file. This is a mechanical move of the proposal test tree into those crates; record `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: proposal lifecycle and questions test suites`. The 44-file count is over the 40-file planning target and inside the 45-file limit.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split coordinator recovery and launch tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Finish moving the 32,600-line coordinator test tree out of engine_lib_test, as two suite crates in one PR. `coordinator_recovery` (16 files) covers preserved work, predecessor and lease handling, positioning, restaging and recovery. `coordinator_launch` (14 files) covers dispatch, execution bookmarks and contracts, progression, spawn failures and review launches. They stay two compile groups because together they are about 23,000 lines, over the suite ceiling. Keep the real cube and lifecycle adapters with their current injected doubles, and do not move dispatch implementation back into runtime. Move the files into the new crate's folder, keep helper semantics and assertions, and keep genuinely private cases with their owner.

Projected effect: remove 12–20 seconds (recovery) and 10–18 seconds (launch) from engine_lib_test execution, with 0–20 seconds off the critical path from the recovery suite alone. Edits to either suite become suite-local; WorkDb/protocol changes still reach these integration suites.

Prerequisite consumed: `engine-test-support` and its fixture-alias contract from "Share engine fixtures and split coordinator admission tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent coordinator_recovery and coordinator_launch suite crates, leaving no coordinator integration tests in engine_lib_test.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/coordinator-recovery/BUILD.bazel`
- `tools/boss/engine/coordinator-recovery/Cargo.toml`
- `tools/boss/engine/coordinator-recovery/src/lib.rs`
- `tools/boss/engine/coordinator-recovery/src/**/*.rs` (~16 files)
- `tools/boss/engine/coordinator-launch/BUILD.bazel`
- `tools/boss/engine/coordinator-launch/Cargo.toml`
- `tools/boss/engine/coordinator-launch/src/lib.rs`
- `tools/boss/engine/coordinator-launch/src/**/*.rs` (~14 files)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`

Estimated size: ~39 files / ~1200 changed lines

Reasoning: Merged because both suites come from one test tree with one helper module, and the second half is what empties that tree. Files: two suite crates (`BUILD.bazel`, `Cargo.toml`, crate root, and all 30 remaining transferred test files) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: large

Dependencies: Share engine fixtures and split coordinator admission tests

### Split app service and policy RPC tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move the remaining request-handler tests out of app_test, as two suite crates in one PR. `review_service_rpc` (11 files) covers the review guide and drivers, PR status, credentials, attachments, engine health and spoke projections. `policy_rpc` (17 files) covers the numbered RPC modules, flags, trust and authorization, automation payloads, approval prompts and task notices. Private inline cases stay with their owner and are explicitly counted, never silently dropped. Keep the genuine socket tests as positive controls for production composition. Move the files into the new crate's folder, compile them against the shared test API, keep genuinely private cases with their owner, and preserve real request routing.

Projected effect: remove 8–15 seconds (review and service) and 10–18 seconds (policy) from app_test execution, with 0–18 seconds off the critical path from the policy suite alone. Edits to either suite become suite-local; this is not isolation from WorkDb/protocol changes.

Prerequisite consumed: `app-test-support` and its test-server API from "Share app fixtures and split frontend session tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent review_service_rpc and policy_rpc suite crates, with every remaining public app test assigned to a suite or counted as private.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/review-service-rpc/BUILD.bazel`
- `tools/boss/engine/review-service-rpc/Cargo.toml`
- `tools/boss/engine/review-service-rpc/src/lib.rs`
- `tools/boss/engine/review-service-rpc/src/**/*.rs` (~11 files)
- `tools/boss/engine/policy-rpc/BUILD.bazel`
- `tools/boss/engine/policy-rpc/Cargo.toml`
- `tools/boss/engine/policy-rpc/src/lib.rs`
- `tools/boss/engine/policy-rpc/src/**/*.rs` (~17 files)
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`

Estimated size: ~40 files / ~1100 changed lines

Reasoning: Merged because both are request/response tests of individual RPC handlers through the same test server. They remain two compile groups because together they are about 21,000 lines. Files: two suite crates (`BUILD.bazel`, `Cargo.toml`, crate root, and all 28 transferred test files) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app board and dispatch tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move board-drag admission, launch and refusal, work-tree, selected-product, pause and dispatch-focus tests (13 files) into one `board_dispatch` suite crate. Keep public database operations and production event publication in the path. Move the files into the new crate's folder, compile them against the shared test API, keep genuinely private cases with their owner, and preserve real request routing.

Projected effect: remove 10–20 seconds from app_test execution, at most 20 seconds off the largest action and 0–20 seconds off the critical path. Board-test-only edits stop entering production app inputs. WorkDb/protocol changes still invalidate this suite; the gain for those edits is smaller parallel compiles.

Prerequisite consumed: `app-test-support` and its test-server API from "Share app fixtures and split frontend session tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent board_dispatch suite crate.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/board-dispatch/BUILD.bazel`
- `tools/boss/engine/board-dispatch/Cargo.toml`
- `tools/boss/engine/board-dispatch/src/lib.rs`
- `tools/boss/engine/board-dispatch/src/**/*.rs` (~13 files)
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`

Estimated size: ~22 files / ~650 changed lines

Reasoning: Board and dispatch behavior is its own capability; pairing it with an unrelated suite would only lower the row count. Files: the `board-dispatch` suite crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all 13 transferred test files) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app coordinator conversation tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move coordinator chat, history, guidance and reset tests plus background handoff and confinement tests (16 files) into one `coordinator_conversation` suite crate. Reuse the nested coordinator_reset modules and their shared fixture rather than creating new coordinator abstractions. Move the files into the new crate's folder, compile them against the shared test API, keep genuinely private cases with their owner, and preserve real request routing.

Projected effect: remove 8–15 seconds from app_test execution; the largest remaining action can fall by up to 15 seconds and the critical path by 0–15 seconds. Conversation-test edits stop rebuilding unrelated app tests; coordinator/WorkDb/protocol dependencies remain real.

Prerequisite consumed: `app-test-support` and its test-server API from "Share app fixtures and split frontend session tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent coordinator_conversation suite crate.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/coordinator-conversation/BUILD.bazel`
- `tools/boss/engine/coordinator-conversation/Cargo.toml`
- `tools/boss/engine/coordinator-conversation/src/lib.rs`
- `tools/boss/engine/coordinator-conversation/src/**/*.rs` (~16 files)
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`

Estimated size: ~25 files / ~700 changed lines

Reasoning: A single conversation capability that already fills one suite at about 13,100 lines. Files: the `coordinator-conversation` suite crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all 16 transferred test files) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Extract reporting and work catalog RPC handlers from app

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Extract two handler owners from app over one shared contract. A small `rpc-handler-context` crate holds the typed request context, response publisher and publication callbacks the handlers use today through ServerState. `rpc-reporting` owns the cost, history and attention-report handlers; `rpc-work-catalog` owns the product, project, idea, dependency and design-document handlers. Reuse the report services and WorkDb rather than adding a generic service layer, and preserve mutation-before-publication and existing response revisions. Move the files into the new crate's folder, re-export compatibility paths downward, and land an exercising production caller and the private-test target in the same PR.

Projected effect: remove 5–12 seconds (reporting) and 2–6 seconds (catalog) from app/app_test execution, with 0–12 seconds off the critical path from reporting alone. Both still depend on WorkDb and protocol, so for those edits this is parallelism and smaller actions, not cache isolation: they stop waiting for runtime and compile beside it. Handler edits leave the other owner cached.

Prerequisite consumed: the baseline ownership map (the dropped guard is not required); no suite migration or sibling library is required.

Task kind: project_task

Major deliverables:

1. One shared request-context contract, independent of ServerState and runtime.
2. Independent rpc-reporting and rpc-work-catalog libraries with private tests and their production callers.
3. Behavior and Clippy tests, configured dependency-boundary evidence, minimal visibility and lower app/runtime source ceilings.

Likely changed files:

- `tools/boss/engine/rpc-handler-context/BUILD.bazel`
- `tools/boss/engine/rpc-handler-context/Cargo.toml`
- `tools/boss/engine/rpc-handler-context/src/lib.rs`
- `tools/boss/engine/rpc-reporting/BUILD.bazel`
- `tools/boss/engine/rpc-reporting/Cargo.toml`
- `tools/boss/engine/rpc-reporting/src/lib.rs`
- `tools/boss/engine/rpc-reporting/src/**/*.rs` (~3 files)
- `tools/boss/engine/rpc-work-catalog/BUILD.bazel`
- `tools/boss/engine/rpc-work-catalog/Cargo.toml`
- `tools/boss/engine/rpc-work-catalog/src/lib.rs`
- `tools/boss/engine/rpc-work-catalog/src/**/*.rs` (~5 files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/handler_helpers.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/usage-report/BUILD.bazel`
- `tools/boss/engine/design-docs/BUILD.bazel`

Estimated size: ~28 files / ~1350 changed lines

Reasoning: Merged because both owners need the same request context; as separate rows each would define it or wait for the other. Files: three new crates (`BUILD.bazel`, `Cargo.toml`, crate root, and the transferred handler files in each crate folder) plus old-package wiring and visibility lists. Estimates count every transferred file.

Scope: in-scope

Effort: large

Dependencies: Enforce engine compilation ownership and growth budgets (dropped; do not wait on it)

### Split storage orchestration tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move the whole storage orchestration tree (24 files, about 11,700 lines) out of engine_lib_test, as two suite crates in one PR. `storage_lifecycle` covers lifecycle, automation, cost and host cases; `storage_review` covers review, evidence and follow-up cases. Share seeding helpers through `engine-test-support`, keep explicit file-backed seeding and transaction behavior, and do not expose the connection lock. Preserve any scale-test changes already merged by their separate owner. Move the files into the new crate's folder, keep helper semantics and assertions, and keep genuinely private cases with their owner.

Projected effect: remove 5–10 seconds (review) and 4–8 seconds (lifecycle) from engine_lib_test execution, with 0–10 seconds off the critical path from the review suite alone. Edits to either suite become suite-local; WorkDb/protocol edits still rebuild these real storage consumers.

Prerequisite consumed: `engine-test-support` and its fixture-alias contract from "Share engine fixtures and split coordinator admission tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent storage_lifecycle and storage_review suite crates.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/storage-lifecycle/BUILD.bazel`
- `tools/boss/engine/storage-lifecycle/Cargo.toml`
- `tools/boss/engine/storage-lifecycle/src/lib.rs`
- `tools/boss/engine/storage-lifecycle/src/**/*.rs` (~12 files)
- `tools/boss/engine/storage-review/BUILD.bazel`
- `tools/boss/engine/storage-review/Cargo.toml`
- `tools/boss/engine/storage-review/src/lib.rs`
- `tools/boss/engine/storage-review/src/**/*.rs` (~12 files)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`

Estimated size: ~35 files / ~900 changed lines

Reasoning: Merged because both suites come from one test tree with one module file and were separate rows only to fit the old 25-file target. Files: two suite crates (`BUILD.bazel`, `Cargo.toml`, crate root, and all 24 transferred test files) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Extract run cost and coordinator usage compilation owners

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Extract usage accounting from runtime as two layers in one PR. `run-cost-capture` owns transcript parsing and capture, reusing transcript-tail and cost-report; WorkDb and hub path and persistence adapters stay above it in runtime. `coordinator-usage` consumes that capture API, with transcript paths and prepared usage facts injected at the existing coordinator callers instead of importing handoff and background-coordinator code. Preserve capture and settlement semantics. Move the files into the new crate's folder, re-export compatibility paths downward, and land an exercising production caller and the private-test target in the same PR.

Projected effect: remove 4–12 seconds (run cost) and 2–6 seconds (coordinator usage) from engine_lib_test, and about 2–5 and 1–3 seconds from runtime execution, with 0–12 seconds off the critical path. Coordinator usage compiles after run cost, so do not add their savings. Parser and capture actions must survive WorkDb implementation edits; usage keeps WorkDb/protocol coupling where persistence requires it.

Prerequisite consumed: the baseline ownership map (the dropped guard is not required); no suite migration or sibling library is required.

Task kind: project_task

Major deliverables:

1. Independent run-cost-capture library with its persistence adapters kept in runtime.
2. Independent coordinator-usage library consuming the capture API through injected facts.
3. Behavior and Clippy tests, configured dependency-boundary evidence, minimal visibility and lower app/runtime source ceilings.

Likely changed files:

- `tools/boss/engine/run-cost-capture/BUILD.bazel`
- `tools/boss/engine/run-cost-capture/Cargo.toml`
- `tools/boss/engine/run-cost-capture/src/lib.rs`
- `tools/boss/engine/run-cost-capture/src/**/*.rs` (~9 files)
- `tools/boss/engine/coordinator-usage/BUILD.bazel`
- `tools/boss/engine/coordinator-usage/Cargo.toml`
- `tools/boss/engine/coordinator-usage/src/lib.rs`
- `tools/boss/engine/coordinator-usage/src/**/*.rs` (~7 files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/run_cost_adapter.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/bg_coordinator.rs`
- `tools/boss/engine/cost-report/BUILD.bazel`
- `tools/boss/engine/transcript-tail/BUILD.bazel`

Estimated size: ~34 files / ~1300 changed lines

Reasoning: Merged because coordinator usage is the first consumer of the capture API; landing them together proves that interface and removes a serial wait between two rows. Files: two new crates (`BUILD.bazel`, `Cargo.toml`, crate root, and the transferred capture and usage files in each crate folder) plus persistence adapters kept in runtime, callers, shared manifests, and visibility lists. Estimates count every transferred file.

Scope: in-scope

Effort: large

Dependencies: Enforce engine compilation ownership and growth budgets (dropped; do not wait on it)

### Extract worker settings compilation owner

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Extract worker_setup and its submodules, directly reusing driver, execution-runner and ssh contracts. Keep its private tests with the new owner and establish a storage-independent compile closure. Move the files into the new crate's folder, re-export compatibility paths downward, and land an exercising production caller and the private-test target in the same PR.

Projected effect: remove 3–10 seconds from engine_lib_test and about 1–3 seconds from runtime execution; largest-action improvement is bounded by 10 seconds and critical-path saving by 0–10 seconds. The new owner must exclude WorkDb from its configured compile closure, which addresses that frequent invalidator directly; protocol can still propagate through driver contracts.

Prerequisite consumed: the baseline ownership map (the dropped guard is not required); no suite migration or sibling library is required.

Task kind: project_task

Major deliverables:

1. Independent worker-settings library and private-test target with no WorkDb in its compile closure.
2. Behavior and Clippy tests, configured dependency-boundary evidence, minimal visibility and lower app/runtime source ceilings.

Likely changed files:

- `tools/boss/engine/worker-settings/BUILD.bazel`
- `tools/boss/engine/worker-settings/Cargo.toml`
- `tools/boss/engine/worker-settings/src/lib.rs`
- `tools/boss/engine/worker-settings/src/**/*.rs` (~27 files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/worker-settings/src/workspace_files.rs`
- `tools/boss/engine/worker-settings/src/workspace_files/*.rs` (~4 files)
- `tools/boss/engine/worker-settings/src/workspace_files/tests/*.rs` (~13 files)
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/execution-runner/BUILD.bazel`

Estimated size: ~39 files / ~800 changed lines

Reasoning: One bounded production owner, unrelated to the other library rows. Files: the `worker-settings` crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all 27 transferred source and private-test files) plus old-package wiring and visibility lists. Estimates count every transferred file, including files that move unchanged. The old 22-file and 30-file estimates counted only files that needed an edit.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets (dropped; do not wait on it)

### Split conflict reconciliation behavior tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Move public conflict-watch behavior (18 test files plus the module file, about 7,900 lines) into one `conflict_reconciliation` suite crate. Add only an exercised observation or sweep hook where needed; genuinely private algorithm tests stay with their owning module and remain counted in the residual unit budget. Move the files into the new crate's folder, keep helper semantics and assertions, and keep genuinely private cases with their owner.

Projected effect: remove 4–10 seconds from engine_lib_test execution for public cases, with at most that largest-action reduction and 0–10 seconds critical-path saving. Private cases retained in the owner are excluded from this forecast. Public conflict-test edits become suite-local; WorkDb/protocol exposure remains.

Prerequisite consumed: `engine-test-support` and its fixture-alias contract from "Share engine fixtures and split coordinator admission tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent conflict_reconciliation suite crate with only the hooks it exercises.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/conflict-reconciliation/BUILD.bazel`
- `tools/boss/engine/conflict-reconciliation/Cargo.toml`
- `tools/boss/engine/conflict-reconciliation/src/lib.rs`
- `tools/boss/engine/conflict-reconciliation/src/**/*.rs` (~19 files)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/src/conflict_watch.rs`

Estimated size: ~28 files / ~850 changed lines

Reasoning: Kept apart from the completion and merge adapters: together the two suites would reach about 43 files, over the 40-file planning target, and they test different services. Files: the `conflict-reconciliation` suite crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all 19 transferred test files) plus old-package wiring and the owning module. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Extract live status runtime compilation owner

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Separate live status processing and refresh observations using the existing broadcaster and resolver interfaces. Inject the stale-worker observation it reads from runtime today, keep composition and refresh scheduling unchanged, and prove there is no upward dependency. Own the sources in `live-status-runtime/src` (move the files into the new crate's folder), re-export compatibility paths downward from core, and land an exercising production caller and the private-test target in the same PR.

Projected effect: remove 3–8 seconds from engine_lib_test and about 1–4 seconds from runtime execution; largest-action reduction is at most 8 seconds and critical-path saving 0–8 seconds. Status edits no longer rebuild sibling production owners. No immunity from WorkDb or protocol through live-state and driver dependencies is claimed without configured-closure proof.

Prerequisite consumed: the baseline ownership map (the dropped guard is not required); no suite migration or sibling library is required.

Task kind: project_task

Major deliverables:

1. Independent live-status-runtime library and private-test target with no runtime dependency.
2. Behavior and Clippy tests, configured dependency-boundary evidence, minimal visibility and lower app/runtime source ceilings.

Likely changed files:

- `tools/boss/engine/live-status-runtime/BUILD.bazel`
- `tools/boss/engine/live-status-runtime/Cargo.toml`
- `tools/boss/engine/compile-query-graph/BUILD.bazel`
- `tools/boss/engine/compile-query-graph/compile_query_graph.py`
- `tools/boss/engine/live-status-runtime/src/lib.rs`
- `tools/boss/engine/live-status-runtime/src/**/*.rs` (~5 files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/live_status.rs` (removed; moved into live-status-runtime)
- `tools/boss/engine/core/src/live_status_loop.rs` (removed; moved into live-status-runtime)
- `tools/boss/engine/core/src/worker_refresh_liveness.rs` (removed; moved into live-status-runtime)
- `tools/boss/engine/core/src/live_status_refresh_tests.rs` (removed; moved into live-status-runtime)
- `tools/boss/engine/core/src/live_status_codex_input_tests.rs` (removed; moved into live-status-runtime)
- `tools/boss/engine/live-status-runtime/src/live_status.rs`
- `tools/boss/engine/live-status-runtime/src/live_status_loop.rs`
- `tools/boss/engine/live-status-runtime/src/worker_refresh_liveness.rs`
- `tools/boss/engine/live-status-runtime/src/live_status_refresh_tests.rs`
- `tools/boss/engine/live-status-runtime/src/live_status_codex_input_tests.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/live-worker-state/BUILD.bazel`
- `tools/boss/engine/utility-model/BUILD.bazel`

Estimated size: ~18 files / ~800 changed lines

Reasoning: One bounded production owner, unrelated to the other library rows. Files: the `live-status-runtime` crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all five transferred source and private-test files) plus old-package wiring, the app caller, and visibility lists. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets (dropped; do not wait on it)

### Split completion and merge adapter tests

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Re-root the completion and merge-poller integration module trees (17 files, about 5,700 lines) as one `completion_merge` service-adapter suite. Keep the real runtime adapters under test with their existing lower-service feature variants; include no production source in the test root. Move the files into the new crate's folder, keep helper semantics and assertions, and keep genuinely private cases with their owner.

Projected effect: remove 3–7 seconds from engine_lib_test execution, yielding at most 7 seconds off the largest action and 0–7 seconds off the critical path. Adapter-test-only edits become local to this suite; lower-service, WorkDb and protocol changes remain legitimate inputs.

Prerequisite consumed: `engine-test-support` and its fixture-alias contract from "Share engine fixtures and split coordinator admission tests"; no sibling suite is required.

Task kind: project_task

Major deliverables:

1. Independent completion_merge suite crate over the real runtime adapters.
2. Old/new libtest name parity, configured-input proof, required Clippy and tests, and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/completion-merge/BUILD.bazel`
- `tools/boss/engine/completion-merge/Cargo.toml`
- `tools/boss/engine/completion-merge/src/lib.rs`
- `tools/boss/engine/completion-merge/src/**/*.rs` (~17 files)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`

Estimated size: ~25 files / ~650 changed lines

Reasoning: Already one suite over two adapter trees. Files: the `completion-merge` suite crate (`BUILD.bazel`, `Cargo.toml`, crate root, and all 17 transferred module and test files) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Extract app connection queue and read admission owners

Goal served: "breaking the giant app and runtime crates and their monolithic test binaries into crates that compile in parallel and invalidate narrowly".

Extract the two halves of the app's connection layer. `rpc-session-queue` owns the queue, sink and broker with only the envelope and metric contracts they need; `rpc-read-admission` owns the existing admission and diagnostics module family. Preserve reserved reply capacity, fanout ordering, backpressure, admission limits and deadlines. Sockets, server state and protocol request classification stay in app, and the real connection path exercises both owners. Keep each source file in the src/ folder of the crate that compiles it, re-export compatibility paths downward, and land an exercising production caller and the private-test target in the same PR.

Projected effect: remove 2–6 seconds (queue) and 1–4 seconds (admission) from app/app_test execution, with 0–6 seconds off the critical path from the queue alone. Neither owner may have WorkDb or runtime in its compile closure, so WorkDb edits leave both cached; protocol envelope changes still rebuild the queue.

Prerequisite consumed: the baseline ownership map (the dropped guard is not required); no suite migration or sibling library is required.

Task kind: project_task

Major deliverables:

1. Independent rpc-session-queue and rpc-read-admission libraries with private tests.
2. Unchanged ordering, backpressure, limits and deadlines, proved through the real app connection path.
3. Behavior and Clippy tests, configured dependency-boundary evidence, minimal visibility and lower app/runtime source ceilings.

Likely changed files:

- `tools/boss/engine/rpc-session-queue/BUILD.bazel`
- `tools/boss/engine/rpc-session-queue/Cargo.toml`
- `tools/boss/engine/rpc-session-queue/src/lib.rs`
- `tools/boss/engine/rpc-session-queue/src/**/*.rs` (~7 files)
- `tools/boss/engine/rpc-read-admission/BUILD.bazel`
- `tools/boss/engine/rpc-read-admission/Cargo.toml`
- `tools/boss/engine/rpc-read-admission/src/lib.rs`
- `tools/boss/engine/rpc-read-admission/src/**/*.rs` (~7 files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/rpc-session-queue/src/session_queue.rs`
- `tools/boss/engine/rpc-session-queue/src/session_write.rs`
- `tools/boss/engine/rpc-session-queue/src/session_end.rs`
- `tools/boss/engine/rpc-session-queue/src/frontend_metrics.rs`
- `tools/boss/engine/app/src/app/frontend_connection.rs`
- `tools/boss/engine/rpc-read-admission/src/read_admission.rs`
- `tools/boss/engine/rpc-read-admission/src/read_admission/*.rs`
- `tools/boss/engine/app/src/app/read_admission/*.rs` (lane, view, and app-owned tests)
- `tools/boss/engine/rpc-session-queue/src/tests/session_sink_queue.rs`
- `tools/boss/engine/rpc-session-queue/src/tests/session_snapshot_queue.rs`

Estimated size: ~26 files / ~1050 changed lines

Reasoning: Merged because both are small WorkDb-free parts of one connection path with the same app caller. They stay two crates so a queue edit leaves admission cached. Files: two new crates (`BUILD.bazel`, `Cargo.toml`, crate root, and the transferred queue, connection, admission, and queue-test files in each crate folder) plus old-package wiring. Estimates count every transferred file.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets (dropped; do not wait on it)

### Reconcile final ownership and measure ordinary CI

Goal served: "Cut the Boss engine's CI critical path and worker CPU"; this row decides whether that happened.

Replay the baseline collector on the first 100 qualifying PR jobs over at least seven days after the last suite or library row merges, with no special cache settings or synthetic key changes. Compare full and matched cohorts, all remaining Rustc/Clippy variants, cache coverage, worker-seconds and measured critical paths. In the same report, reconcile source-derived test names from before and after the split on Linux and Darwin, record that the compilation ceilings were dropped and must not be recreated, and remove source declarations and fixture hooks the census proves have no owner. Do not delete tests. Open the PR once the CI sample is complete. Record missed targets plainly and update the design if a residual owner is still the bottleneck.

Projected effect: 0 additional compiler seconds saved; this checks the cumulative goals of PR p50 ≤8 minutes, p90 ≤18 minutes and largest Linux engine Rustc median ≤100 seconds against ordinary CI. Report changes by WorkDb/protocol, leaf and test-only edit classes rather than attributing all wins to narrower invalidation.

Task kind: project_task

Major deliverables:

1. Before/after CI evidence against the 8/18-minute job targets and the 100-second largest-action target, with sample sizes, queueing, retries and unknown cache observations.
2. Whole-engine test-name reconciliation and removal of stale declarations/fixture hooks with no owner, with full engine test and Clippy results. No test deletion or compilation ceilings.
3. Updated design identifying observed gains and unmet criteria, including the dropped growth-budget guard.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/docs/investigations/engine-crate-split-acceptance.md`
- `tools/boss/docs/designs/split-boss-engine-test-and-library-crates-for-parallel-cache-friendly-rust-builds.md`

Estimated size: ~11 files / ~1200 changed lines

Reasoning: Merged from the separate ownership audit and CI measurement: both write one acceptance report. Files: the report and this design, plus any source/fixture declaration the final census proves ownerless. The actual acceptance change removes one orphaned app test fixture file; earlier split PRs made the BUILD and fixture changes. No budget file exists or was added.

Scope: in-scope

Effort: large

Dependencies: Extract app connection queue and read admission owners, Extract live status runtime compilation owner, Extract reporting and work catalog RPC handlers from app, Extract run cost and coordinator usage compilation owners, Extract worker settings compilation owner, Split app board and dispatch tests, Split app coordinator conversation tests, Split app proposal tests, Split app service and policy RPC tests, Split app worker pane and probe tests, Split completion and merge adapter tests, Split conflict reconciliation behavior tests, Split coordinator recovery and launch tests, Split storage orchestration tests

Non-blocking merge-order hints:

- Split coordinator recovery and launch tests / Split storage orchestration tests: May implement in parallel. If both PRs are ready together, merge Split coordinator recovery and launch tests first because both edit the core BUILD, runtime root and source budgets; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Split storage orchestration tests / Extract run cost and coordinator usage compilation owners: May implement in parallel. If both PRs are ready together, merge Split storage orchestration tests first because both edit the core BUILD, runtime root and source budgets; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Extract run cost and coordinator usage compilation owners / Extract worker settings compilation owner: May implement in parallel. If both PRs are ready together, merge Extract run cost and coordinator usage compilation owners first because both edit the core BUILD, runtime root and source budgets; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Extract worker settings compilation owner / Split conflict reconciliation behavior tests: May implement in parallel. If both PRs are ready together, merge Extract worker settings compilation owner first because both edit the core BUILD, runtime root and source budgets; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Split conflict reconciliation behavior tests / Extract live status runtime compilation owner: May implement in parallel. If both PRs are ready together, merge Split conflict reconciliation behavior tests first because both edit the core BUILD, runtime root and source budgets; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Extract live status runtime compilation owner / Split completion and merge adapter tests: May implement in parallel. If both PRs are ready together, merge Extract live status runtime compilation owner first because both edit the core BUILD, runtime root and source budgets; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Split app worker pane and probe tests / Split app proposal tests: May implement in parallel. If both PRs are ready together, merge Split app worker pane and probe tests first because both edit the app BUILD, test root and shared fixture hooks; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Split app proposal tests / Split app service and policy RPC tests: May implement in parallel. If both PRs are ready together, merge Split app proposal tests first because both edit the app BUILD, test root and shared fixture hooks; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Split app service and policy RPC tests / Split app board and dispatch tests: May implement in parallel. If both PRs are ready together, merge Split app service and policy RPC tests first because both edit the app BUILD, test root and shared fixture hooks; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Split app board and dispatch tests / Split app coordinator conversation tests: May implement in parallel. If both PRs are ready together, merge Split app board and dispatch tests first because both edit the app BUILD, test root and shared fixture hooks; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Extract reporting and work catalog RPC handlers from app / Extract app connection queue and read admission owners: May implement in parallel. If both PRs are ready together, merge Extract reporting and work catalog RPC handlers from app first because both edit the app BUILD, manifest and composition root; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Share app fixtures and split frontend session tests / Extract reporting and work catalog RPC handlers from app: May implement in parallel. If both PRs are ready together, merge Share app fixtures and split frontend session tests first because both edit the app BUILD and composition root; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
- Share app fixtures and split frontend session tests / Extract app connection queue and read admission owners: May implement in parallel. If both PRs are ready together, merge Share app fixtures and split frontend session tests first because both edit the app composition root and the session queue tests; the later PR forward-ports the earlier changes. This is merge coordination, not an implementation prerequisite.
