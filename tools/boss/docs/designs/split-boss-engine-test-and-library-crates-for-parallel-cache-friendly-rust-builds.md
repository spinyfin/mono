# Independently compiled Boss tests need shared fixture libraries and smaller production owners

- Date: 2026-12-15.
- Status: proposed; this document changes no executable behavior.
- Source inspected: `bd49b194`, with 310 app Rust files and 469 runtime Rust files.
- Related: [original engine extraction](split-engine-core-for-build-incrementality.md), [credential dependency cuts](shorten-the-boss-engine-s-rust-build-critical-path.md), and [native test sharding](../../../../docs/investigations/rust-test-sharding-engine-lib-test.md).

The central bet is that separately compiled test suites, sharing compiled fixtures rather than production source, will reduce both the longest Rust action and repeated compiler work. Library extraction is also necessary: replacing a large test action with a long production-library → fixture → test chain would merely move the bottleneck.

## Verdict

Split the public-behavior suites first, extract narrowly owned runtime and app libraries alongside that work, and retain private tests with their implementation owners. Introduce a failing source-ownership and size ratchet before the migration, not a warning after it. Keep the existing cache, compiler settings, sandbox, native execution shards, and credential boundaries.

Use new crate roots over existing module paths initially. Compilation ownership, not physical relocation, creates the cache boundary; a repository-wide rename would add review work without improving it. The implementation plan budgets import and interface changes, build declarations, tests, and manifests, but does not disguise large file moves as small edits.

## Goals

- Reduce PR `bazel-build-test` elapsed time and total uncached compiler work by compiling independent suites and libraries in parallel.
- Stop a test-only edit from changing production Rustc inputs; stop a focused library edit from rebuilding unrelated sibling libraries.
- Reduce the cost of unavoidable WorkDb/protocol invalidation without claiming those real dependencies can all disappear.
- Preserve test membership, assertions, platform coverage, jj compatibility twins, fixture behavior, transaction boundaries, and engine behavior.
- Enforce a continuing bound on compilation units so new capabilities cannot silently accumulate in app/runtime again.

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

The original design required one-way dependencies but recorded no enforced aggregate crate-size ceiling or ownership ratchet. A file-size limit and worker guidance do not bound a crate containing hundreds of individually legal files. No recorded exception authorizing indefinite regrowth was found; the missing enforceable decision is itself the finding. The new guard measures compilation ownership, including in-place sources, so changing directories cannot evade it.

## Alternatives considered

| Alternative                                                                         | Checkable result and reason not selected                                                                                                                                                                                                                                                                      |
| ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Increase native shard counts                                                        | Existing sharding successfully reduced execution latency and eliminated duplicate full-crate compiles. It still produces one Rustc and one Clippy action per test binary; it cannot parallelize that front end. Retain shards where execution needs them.                                                     |
| Several filtered targets inheriting `crate = :app` or `:runtime`                    | Each target recompiles the same production source. A configured action-input census detects the duplication. This recreates the failure that native sharding previously fixed.                                                                                                                                |
| External tests only, with all libraries unchanged                                   | Removes repeated test bodies and isolates test edits, but app's 94-second production action and runtime's fixture variant remain predecessors. It is a useful first landing, not the complete design.                                                                                                         |
| Move every source file to a new directory immediately                               | Rust compilation boundaries can be established without the rename. Hundreds of touched files violate current review limits; the original extraction's mechanical-move exceptions are not available here. Physical ownership may follow normal maintenance, but is not a scheduled cleanup campaign.           |
| Introduce one universal engine-service interface or split all WorkDb/protocol types | High-fanout contracts would still invalidate consumers, while broad interface and transaction changes exceed this build-focused scope. Existing narrow credential, publisher, runner, and host contracts are good precedent precisely because their implementations are separate and their consumers bounded. |
| Enforce only action wall-time thresholds                                            | Queueing and host load can fail an unrelated PR, while cache hits can conceal a growing crate. Timing remains an acceptance metric; a deterministic source/ownership test provides the continuing merge gate.                                                                                                 |

## Chosen approach

### Compilation ownership and fixture identity

Add independent `rust_test(srcs = ..., crate_root = ..., deps = [...])` targets. A suite's root contains imports and test modules, never `include!`/`#[path]` of app/runtime production roots. Existing test files may stay at their paths through declared filegroups and `#[path]` module declarations. Remove their ownership from the original test tree and from production `srcs` in the same PR. Cargo manifests describe the same roots; Bazel remains the build/test runner.

Create two **testonly ordinary libraries**: `engine-test-support` for storage/service fixtures and `app-test-support` for server/socket fixtures. Reuse `recovery-fixtures`, `test-git`, WorkDb's fixture API, execution-contract doubles, and existing `ServerStateOverrides`. Do not copy their implementations or put fixtures in a facade every production crate imports. The first consumers land in the same PR as each support boundary.

The support libraries compile once per configuration and contain no test inventory. In particular, a `testonly` library is not rustc `--test`. Shared helpers live there instead of being textually included in every suite. App support exposes an opaque test server, request dispatch/socket clients, snapshots, and deliberate injected collaborators. Add a narrow hook only with an exercising test; do not make `ServerState` and every field public or expose SQLite connection locks.

Preserve **Rust type identity** as well as behavior. Existing runtime fixture aliases substitute WorkDb, dispatch, completion, and other feature-enabled libraries. A fixture WorkDb cannot be passed to a production variant expecting a different crate's WorkDb merely because their structs look equal. All targets in one fixture graph must use the same aliases and variant closures. Share that configuration once, with named visibility, and check it through configured action inputs.

During migration, retain the existing `runtime_test_support` rlib and permit one analogous app fixture rlib if a test hook cannot yet use the production API. They compile without `--test`, once each, not once per suite. This design does **not** claim to eliminate all feature variants: moving test helpers alone cannot do that. Move variant-specific hooks into extracted small owners when possible; measure the remaining rlib and Clippy cost explicitly. No test fixture may cause test behavior to ship in production accidentally.

Private algorithm/state-machine tests remain with their owner, especially inline tests that cannot be relocated by an import change. Extract the owning production module with those tests when that is the smaller boundary. Residual app/runtime private-test targets remain during and after v1, but lose the large external cohorts, acquire enforced non-growth budgets, and must meet the final action-time target. Their existence is not credited as eliminating a production recompile. This bounded split is the chosen v1 scope; complete elimination of every private-test compile is not needed for the stated performance target.

### Test-suite shape

Start with **16 independent behavior-test crates**, plus the retained private-unit targets and unit targets of extracted libraries. These are compile groups, not sixteen new copies of the engine. Split the largest existing public cohorts first; use the ownership census to balance within each concern, not to invent more full-engine targets.

| Suite family                     | Compile groups | Existing source anchors and access                                                                                                                              |
| -------------------------------- | -------------: | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Dispatch coordinator integration |              3 | `core/src/coordinator_tests`: admission/pools; workspace/recovery; launch/review. Existing public dispatch API and shared `helpers.rs`.                         |
| Storage orchestration            |              2 | `core/src/storage_orchestration_tests`: lifecycle/automation; review/evidence. Preserve explicit file-backed fixture seeding; no storage-private API expansion. |
| Completion and merge integration |              1 | `completion_integration_tests`, `merge_poller_integration_tests`; real adapters with injected external services.                                                |
| Conflict reconciliation          |              1 | `conflict_watch_tests`; expose a bounded sweep/observation seam or retain genuinely private cases in the owning unit target.                                    |
| App proposal handling            |              2 | `app/tests/proposals.rs` and nested `proposals/`: lifecycle/PR outcomes and questions/plans. Shared server fixture, real request routing.                       |
| App board and dispatch           |              1 | `board_drag_*`, `dispatch_*`, work-tree, selected-product and pause tests.                                                                                      |
| App frontend/session behavior    |              1 | `app_channel`, `session_*`, invalidation, freshness, peer and subscription behavior.                                                                            |
| App coordinator conversations    |              1 | `coordinator_*`, `coordinator_reset/`, background handoff/confinement.                                                                                          |
| App worker pane lifecycle        |              1 | `worker_pane_*`, readoption, tmux teardown, shutdown and viewer tests.                                                                                          |
| App probe and progress delivery  |              1 | `probe_*`, worker events, semantic progress, deadlines and resumed-turn activity.                                                                               |
| App review and service RPC       |              1 | Review-guide, review drivers, PR status, credentials, attachments, engine health and other service RPC cases.                                                   |
| App policy/remaining public RPC  |              1 | Existing numbered RPC modules, flags, trust, automation payloads, task notices and other public cases not above.                                                |

This is nine app groups and seven runtime groups. The admission investigation produces an exhaustive source-derived ownership map, including inline private items and nested modules; this table names the architecture, not a second hand-maintained test inventory. Cohorts with more source files than the PR limit can be re-rooted without editing every source file. If an import/privacy conversion actually exceeds the footprint, amend and revalidate the plan **before** starting that cohort; never assume the scheduler will split an oversized task.

Preserve module-qualified test names where practical. At every transfer, run libtest listing through `bazel test ... --test_arg=--list` on old/new revisions and compare derived identities, including ignored/platform-gated cases; record intentional prefix changes as a mapping. A count alone cannot prove preservation. Do not execute test binaries directly. Keep real socket composition tests, sandbox runfiles, deadlines, jj twins, manual live-test tags, and native sharding attached to the new owner.

### Library seams

All new owners receive explicit consumer visibility and minimal dependencies. The root/BUILD can initially live beside the new manifest while its declared source files remain in the old tree. The owning crate root supplies explicit imports instead of a broad `pub use runtime::*`. Production source must be compiled by only that owner; compatibility re-exports in runtime/app point down to it.

| New owner             | Concrete cut and interface                                                                                                                                                      | Expected path/cache effect; validation                                                                                                                                                                                                                                                                     |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `worker-settings`     | `core/src/worker_setup.rs` and its five submodules; keep settings render/write policy with private tests. Import driver, execution-runner and ssh helpers directly.             | Removes about 10k source/test lines from runtime's owning compile. Its closure should not contain WorkDb; driver/protocol edits can still affect it transitively. Runtime edits no longer rebuild its private suite. Expected 3–10 s reduction on affected runtime test execution, subject to measurement. |
| `run-cost-capture`    | `run_cost.rs` and `run_cost/`; existing `TranscriptTail`, `cost-report` and value types. Keep WorkDb/hub lookup and persistence adapters above the parser/capture boundary.     | About 9.5k total lines in the current owner. Parser/capture actions should survive WorkDb implementation edits; persistence adapters will not. Expected 4–12 s off residual runtime test compilation and a new parallel owner action.                                                                      |
| `coordinator-usage`   | `coordinator_usage.rs`, `coordinator_usage/`; inject transcript paths and prepared usage facts instead of importing coordinator handoff/background-coordinator implementations. | About 5k lines. Reuse run-cost capture; this introduces a serial edge between these two small owners, so do not add their savings. DB persistence remains coupled where required. Expected 2–6 s residual reduction.                                                                                       |
| `live-status-runtime` | `live_status_loop.rs`, `live_status.rs`, `worker_refresh_liveness.rs`; retain broadcaster/resolver traits, inject refresh observations.                                         | Removes status processing from unrelated runtime edits. Keep driver, live-state and utility dependencies; do not promise protocol immunity. Expected 3–8 s residual reduction; check no upward runtime dependency.                                                                                         |
| `rpc-read-admission`  | `app/read_admission.rs` and six child files; connection permits, deadlines and diagnostics, retaining current limits.                                                           | Small, already cohesive owner; no WorkDb dependency, protocol request classification remains an adapter if needed. Expected 1–4 s off app's compile; private contention tests no longer need the whole app.                                                                                                |
| `rpc-session-queue`   | `session_queue.rs` owns queue/broker/sink, plus the small envelope/metric contracts it actually uses. Socket tasks stay in app.                                                 | Separates queue code from WorkDb/runtime. Protocol envelope changes still rebuild it. Expected 2–6 s app reduction, with independently compiled queue tests. Preserve reply reservation, ordering and backpressure.                                                                                        |
| `rpc-reporting`       | `cost.rs`, `history.rs`, `attention_report.rs` and report-specific helpers; typed request context and response publisher instead of `Arc<ServerState>`.                         | Depends on WorkDb/report/protocol, but not runtime. These actions can compile alongside residual runtime after shared inputs; reporting edits leave sibling handlers cached. Expected 5–12 s off the app predecessor, not zero rebuilds on WorkDb edits.                                                   |
| `rpc-work-catalog`    | `products.rs`, `projects.rs`, `ideas.rs`, `dependencies.rs`, `design_docs.rs`; owned request context, publication callbacks and service handles.                                | Same parallelism opportunity for roughly 1.4k handler lines. Keep DB mutation and revision publication ordering intact. Expected 2–6 s app reduction; actual protocol consumers still invalidate.                                                                                                          |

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

### Enforced regrowth guard

Add a mandatory Bazel architecture test, reusing the `genquery`/compile-attribute walker precedent in `core/tests/credential_compile_boundary_test.py`. Refactor reusable graph parsing only as needed; do not build an unrelated graph framework. Feed it declared source files and graph outputs; never start nested Bazel in a hermetic test.

The first guard PR establishes measured, reviewed ceilings for the existing app/runtime production, fixture and test units. It immediately rejects increases; each extraction lowers the old owner's ceiling in the same PR. A legacy ceiling is tied to the actual source owner/closure, not just a target name, and cannot be copied to a new target. New focused production owners start with a 12k physical-line ceiling and independent behavior suites with 15k; private tests in those owners count toward a 25k combined test-compile ceiling. These starting values accommodate the inspected 9.5k cost and 10k settings cohorts, while keeping new owners far below the existing roots. Existing residual budgets are measured, not guessed from the old test percentages.

Fail the required CI check when any of these occurs:

1. An owned compilation unit exceeds its reviewed ceiling, or a changed source appears in several independent production owners. A library and its own private-unit variant are one logical owner; they still have separate compile-size reports.
2. A new test target inherits a large app/runtime root, or includes that root indirectly through `srcs`, `crate_root`, `include!`, or a module path. Merely spelling `rust_test(srcs = ...)` is not sufficient compliance.
3. A relocated test source is still declared in a production Rustc source set, a reachable source is undeclared, or an extracted implementation imports the upper app/runtime/facade. Follow actual module roots and declared graph edges across old filesystem paths.
4. A covered test/source disappears from ownership during transfer, or a fixture alias graph mixes incompatible crate variants. Derive membership from real source/target graphs and libtest lists, never a hand-written count or enum inventory.

The test runs in ordinary `bazel-build-test` and integrity target sets, is not `manual`, and is independently selected by the repository check wiring when engine/build ownership changes. Wire a required external check through the existing checkleft mechanism if necessary; do not depend on an optional comment bot. Missing graph inputs, unsupported module syntax, or unresolved ownership fail closed with a diagnostic. Include mutation tests for alias hiding, a renamed large root, broadened globs, hidden `include!`, duplicate ownership and a new unregistered crate. These parser tests complement actual configured-action checks; they do not replace them.

Budget increases are reviewed architecture changes, not automatic updates to today's size. No bypass, exclusion, warning-only rollout, or percentage-only ratio can bless new growth. Keep elapsed-time targets out of this deterministic gate because cache hits and queueing make them unsuitable for every PR. The separately filed AGENTS.md/CLAUDE.md guidance states where new capabilities belong; the guard implementation updates that existing guidance to link here, without adding a second guidance task.

### Performance targets and acceptance

The v1 targets are **PR p50 ≤8 minutes and p90 ≤18 minutes**, compared with 11.4/24.7 minutes, and **largest engine Rustc action median ≤100 seconds, p90 ≤150 seconds on Linux**, with a quiet-load median target ≤75 seconds. Count every remaining production, fixture and private-test variant, not only the newly named targets. These are explicit goals, not forecasts proved by source counts; runtime's residual private suite and fixture variants are the largest risk.

For matched Linux jobs additionally target at least a 30% reduction in the measured build critical-path p50 and at least a 20% reduction in total uncached Rustc-plus-Clippy execution seconds for shared-dependency edits. Do not promise a universal tail bound under oversubscription. Report both the complete job population and a prespecified matched-load/platform cohort; missing the full-population target remains visible even if the matched cohort improves.

Use the first 100 qualifying post-migration PR jobs over at least seven days, comparing a frozen pre-migration cohort with the same inclusion rules. Record sample sizes per action; if there are fewer than 20 misses for a target, report its timing sample as insufficient instead of treating a cached run as a zero-second compile. Keep failures, retries and load strata visible. Obtain that evidence through ordinary CI, without new cache-busting edits or synthetic key changes.

Per-PR structural acceptance uses genuine configured `aquery` inputs plus ordinary builds/tests: a moved-test edit affects only its suite/support; a queue implementation edit does not rebuild runtime/settings; a WorkDb edit leaves proved storage-independent owners reusable; a protocol edit may invalidate legitimate consumers. Existing feature flags, credential boundaries and runtime behavior stay unchanged. Run affected tests, the full required Clippy target set, and `bin/checkleft run`; final acceptance runs `bazel test //tools/boss/engine/...` with the repository sandbox.

Clippy is part of the cost model. Every new test root adds a Clippy front end and linker work, while shared production/fixture libraries are checked once per variant. Record total actions, uncached worker-seconds, longest Clippy action and test runtime as well as Rustc. Keep aspect coverage of all suites, including existing manual-target coverage. If a split lowers one action but raises the total or creates a longer serial fixture chain, rebalance within the same behavior family; do not suppress Clippy or drop coverage.

## Risks / open questions

- **Privacy and footprint:** the complete access classification is an explicit investigation gate. Existing app tests access private `ServerState`, nested handlers and sibling helpers. A narrow test API may be more expensive than expected; the plan must be amended before an oversized conversion, not after starting it. The API design is selected here; no blanket visibility widening is authorized.
- **Residual compile cost:** private inline tests and whole-library fixture variants remain real work. The final report must measure them, state any missed target, and revise the design if further cuts are necessary. Renaming a surviving giant action is not success.
- **In-place ownership:** old source paths are intentional. Module-root and configured-action checks must prevent broad globs from recapturing them. Rust visibility remains narrow at crate/package boundaries; filesystem location does not grant ownership.
- **Behavioral equivalence:** preserve transaction atomicity, commit-before-publication, shutdown/cancellation, response ordering, and process isolation. A fixture that simulates routing is not equivalent to the real server. Library extractions must have exercising production callers and real composition tests in the same PR.
- **Concurrent changes:** the scale-test removal and credential project may change target names or aliases. Rebase each PR on the default branch and preserve their changes; no stacked PR or dependency on an unmerged implementation is required by this design.
- **Activation:** this design ships inert until implementation PRs land. Structural build/test extractions require no production runtime flag. If an implementation changes admission, dispatch, background activity, or external-service behavior, it has exceeded the behavior-preserving boundary and must separately satisfy the default-on engine kill-switch policy.
- **Review decision:** approve or revise the bounded v1 strategy and its quantitative targets through normal design review. There is no unresolved owner-only choice blocking publication of this design, and no questions manifest is needed.

### Scheduling by expected win

The breakdown starts with the baseline, enforced guard and exercised fixture contracts because the high-value migrations consume their outputs. Remaining entries are ordered by their projected action reduction, with the larger app action breaking ties: pane/probe/proposal/board cohorts first, then the other large cohorts, cost capture and reporting, and the smaller owners interleaved with the remaining suite cuts. The app fixture landing may temporarily lengthen a serial path; its eight independent consumers are the reason to make that investment. This is priority order, not a serial execution order.

Each row states its projected Rustc effect, bound on largest-action improvement, critical-path range and cache effect. The timing ranges are planning hypotheses based on the measured parent actions and the inspected cohort sizes/access boundaries, not fitted estimates or new measurements; the baseline investigation must revise them if the actual action graph contradicts the ranking. A zero lower bound on critical-path improvement is intentional: another parallel branch may remain critical. Never add the ranges, deduct the same fixture work twice, or interpret them as predicted cache-hit percentages. WorkDb (44/100 historical PRs) and protocol (23/100) remain real invalidators for integration suites and DB-backed handlers; those cuts reduce repeated front-end work or enable parallelism. Only proved storage-independent library closures receive a WorkDb cache-isolation claim.

After engine-test-support lands, all six remaining runtime cohorts may implement in parallel; after app-test-support lands, all eight remaining app cohorts may implement in parallel. All eight library cuts may start after the guard except coordinator usage, which consumes the run-cost-capture API. Suite completion does not gate library extraction. The final parity audit joins all these branches; its acceptance gate governs project completion, not permission to skip checks within earlier PRs.

Shared BUILD/root, fixture and budget edits are handled by non-blocking merge-order hints. They define which ready PR lands first and require the later PR to forward-port both changes preservingly; they do not make one cohort wait to begin work on another. Root manifest/lockfile additions alone are incidental overlap. Effort is medium for the established cohort pattern and bounded library cuts; large is reserved for baseline discovery, the guard, the two first fixture consumers and the first production-boundary pattern.

## Proposed implementation task breakdown

Breakdown size: 28 entries (28 in-scope, 0 deferred) — The baseline and guard precede sixteen existing behavior-suite boundaries, eight exercised production-library cuts, a cross-suite parity audit and real-CI acceptance across 779 Rust files; these distinct owners require 28 reviewable PRs, with independent work parallel after its consumed fixture or guard contract and only shared-file merge coordination.

### Freeze compiler baseline and test ownership

Freeze a reproducible Buildkite cohort and classify every app/runtime test module by owning production module, private access and fixture dependencies. Validate the chosen split and compare the proposed library-cut ranking before any migration begins. Produce exact per-cohort source sets and verify that the following estimates fit; amend and resubmit the plan before starting a cohort whose real footprint does not fit.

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

Reasoning: Discovery is a real gate: current aggregate timings lack the frozen artifact manifest, and private access determines reviewable boundaries. No prototype or cache bypass.

Scope: in-scope

Effort: large

Dependencies: none

### Enforce engine compilation ownership and growth budgets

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
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/build-analysis/source_ownership.rs`
- `tools/boss/build-analysis/BUILD.bazel`
- `tools/boss/build-analysis/Cargo.toml`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `CHECKS.yaml`
- `tools/boss/engine/AGENTS.md`
- `tools/boss/engine/CLAUDE.md`

Estimated size: ~15 files / ~1450 changed lines

Reasoning: One exercised compilation boundary; existing source paths remain in place, with no mass move.

Scope: in-scope

Effort: large

Dependencies: Freeze compiler baseline and test ownership

### Share engine fixtures and split coordinator admission tests

Create a testonly engine-test-support rlib by reusing the current 300-line support module and the common coordinator fixture. Establish one consistent fixture-alias graph and exercise it immediately with the coordinator admission/pool suite. Leave production sources out of the suite root and remove transferred test inputs from runtime in this PR.

Projected effect: remove 12–20 seconds from engine_lib_test execution for the admission cohort; the largest-action improvement is at most that range and the build critical-path saving is 0–20 seconds depending on which branch is critical. Relocated admission-test edits stop invalidating runtime; WorkDb/protocol edits still reach the fixture graph.

Task kind: project_task

Major deliverables:

1. Compiled shared fixtures and an independently compiled admission/pool suite covering pool, pool-contract, overflow, focus and pause behavior.
2. Real test-name/behavior parity, jj-twin wiring, Clippy coverage and a reduced runtime source budget.

Likely changed files:

- `tools/boss/engine/engine-test-support/BUILD.bazel`
- `tools/boss/engine/engine-test-support/Cargo.toml`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/test_support.rs`
- `tools/boss/engine/core/src/coordinator_tests/helpers.rs`
- `tools/boss/engine/core/src/coordinator_tests/mod.rs`
- `tools/boss/engine/core/src/coordinator_tests/*.rs` (~6 files)
- `tools/boss/engine/core/tests/coordinator_admission.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`

Estimated size: ~20 files / ~1400 changed lines

Reasoning: One exercised compilation boundary; existing source paths remain in place, with no mass move.

Scope: in-scope

Effort: large

Dependencies: Enforce engine compilation ownership and growth budgets

### Share app fixtures and split frontend session tests

Create app-test-support with an opaque server fixture, production request routing, explicit collaborator injection and snapshots. Reuse ServerStateOverrides and existing test helpers. The frontend/session cohort exercises this API in the same PR. If necessary create one non-test app fixture rlib using the existing runtime fixture identity; never one full-library compile per suite.

Projected effect: remove 8–15 seconds of frontend/session test bodies from app_test. Creating the shared app fixture rlib may initially add a 0–15-second serial cost, so this first landing can range from a 15-second critical-path regression to a 15-second saving; it is justified by the eight consumers it unlocks. The largest remaining action must be measured across the new fixture and old private-test branch. Session-test-only edits stop invalidating production app; WorkDb/protocol edits still reach fixtures.

Prerequisite consumed: engine-test-support fixture constructors and consistent runtime/WorkDb aliases.

Task kind: project_task

Major deliverables:

1. Compiled app fixtures and the independent frontend/session suite using real routing/socket paths.
2. Narrow access API, consistent fixture aliases, preserved test identities/runfiles/shards and reduced app source inputs.

Likely changed files:

- `tools/boss/engine/app-test-support/BUILD.bazel`
- `tools/boss/engine/app-test-support/Cargo.toml`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app/tests/frontend_session.rs`
- `tools/boss/engine/app/src/app/tests/{app_channel,session_*,read_freshness,peer_disconnect,invalidation_routing}.rs` (~8 files)
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/tests/compilation_budgets.json`

Estimated size: ~21 files / ~1450 changed lines

Reasoning: One exercised compilation boundary; existing source paths remain in place, with no mass move.

Scope: in-scope

Effort: large

Dependencies: Share engine fixtures and split coordinator admission tests

### Split app worker pane lifecycle tests

Separate worker pane interaction, lifecycle, reattach, readoption, teardown, viewer and shutdown behavior. Preserve real process-isolation/runfiles boundaries and use the existing tmux doubles through compiled support. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 12–22 seconds from app_test execution, the largest bounded app cohort saving; largest-action reduction is at most 22 seconds and critical-path saving 0–22 seconds. Pane-test-only edits become suite-local, while WorkDb/protocol and shared fixture edits retain their genuine dependency fanout.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent worker_pane_lifecycle test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/worker_pane_lifecycle.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/{worker_pane_*,worker_readoption*,worker_process_reaping,tmux_*,viewer_reconcile,shutdown_workers}.rs` (~13 files)
- `tools/boss/engine/app/src/app/tests/tmux_stub.rs`

Estimated size: ~21 files / ~1400 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app probe and progress tests

Separate probe interruption/delivery/deadline and semantic-progress ingress cases. Shared helpers such as probe dispatch and long-tool-call setup become compiled fixture functions, not cross-suite source inclusions. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 10–20 seconds from app_test execution, at most 20 seconds off the largest action and 0–20 seconds off the critical path. Probe/progress test edits stop recompiling app and sibling suites. WorkDb/protocol changes still rebuild the suite, but its front end is smaller.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent probe_progress test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/probe_progress.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/{probe_*,worker_probe_dispatch,semantic_progress_ingress,resumed_turn_activity,driver_start_signal,hung_progress_broadcast}.rs` (~11 files)
- `tools/boss/engine/app/src/app/tests/worker_pane_interaction.rs`

Estimated size: ~19 files / ~1350 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app proposal lifecycle tests

Separate proposal submission, terminal outcomes, PR publication, no-op and review-loop cases; these are behavioral tests against the actual handler, not a second proposal implementation. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 10–20 seconds from app_test execution; largest-action reduction is at most 20 seconds and critical-path saving 0–20 seconds once shared app fixtures exist. Proposal-test-only edits no longer recompile production app or sibling suites; WorkDb/protocol invalidation is unchanged.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent proposal_lifecycle test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/proposal_lifecycle.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/proposals.rs`
- `tools/boss/engine/app/src/app/tests/proposals/{pr_created_seam,worker_terminal_protocol,review_outcomes,review_guide_loop,agy_review_loop,force_launched_resume,effort_escalation,major_deferred_scope}.rs` (~8 files)
- `tools/boss/engine/app/src/app/tests/{no_op_declarations,unobserved_proposals,create_revision_actor}.rs` (~3 files)

Estimated size: ~19 files / ~1200 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app board and dispatch tests

Separate board-drag admission, launch/refusal, work-tree, selected-product, pause and dispatch-focus behavior. Keep public DB operations and production event publication in the path. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 10–20 seconds from app_test execution, at most 20 seconds off the largest action and 0–20 seconds off the critical path. Board-test-only changes stop entering production app inputs. WorkDb/protocol changes still invalidate this suite; the gain for those edits is smaller parallel compiles.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent board_dispatch test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/board_dispatch.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/{board_drag_*,dispatch_*,work_tree_delta,selected_product,pause_*,transition_dispatch_gap}.rs` (~14 files)

Estimated size: ~21 files / ~1200 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split coordinator workspace recovery tests

Move compilation ownership of preserved-work, lease, positioning and recovery tests into the second coordinator suite. Keep real cube/lifecycle adapters with their current injected doubles. Re-root existing files rather than relocating them; preserve helper semantics and assertions. Parallel cohort PRs preserve shared BUILD/root edits at merge time.

Projected effect: remove 12–20 seconds from engine_lib_test execution; reduce the largest remaining action by up to that amount and the critical path by 0–20 seconds. Recovery-test-only edits become suite-local; WorkDb/protocol changes still legitimately reach this integration suite.

Prerequisite consumed: engine-test-support and its fixture-alias contract from Share engine fixtures and split coordinator admission tests; no other cohort output is required.

Task kind: project_task

Major deliverables:

1. Independent coordinator_recovery behavior-test crate with only its needed fixture dependencies.
2. Old/new libtest identity comparison, configured-input proof, required Clippy/tests and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/tests/coordinator_recovery.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/src/coordinator_tests/mod.rs`
- `tools/boss/engine/core/src/coordinator_tests/{recovery*,preserved_work*,lease*,positioning_refusal,blocked_workspace,conflict_workspace,stacked_restore_retry}.rs` (~12 files)

Estimated size: ~20 files / ~1100 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Split coordinator launch and review tests

Transfer the remaining coordinator launch/review, execution-bookmark and progression cases to the third suite, including nested test modules. Finish removing the coordinator integration tree from engine_lib_test; do not move the dispatch implementation back into runtime. Re-root existing files rather than relocating them; preserve helper semantics and assertions. Parallel cohort PRs preserve shared BUILD/root edits at merge time.

Projected effect: remove 10–18 seconds from engine_lib_test execution; largest-action reduction is bounded by that range and critical-path reduction by 0–18 seconds. Launch/review test edits stop rebuilding runtime or the other coordinator suites; shared WorkDb/protocol invalidation remains.

Prerequisite consumed: engine-test-support and its fixture-alias contract from Share engine fixtures and split coordinator admission tests; no other cohort output is required.

Task kind: project_task

Major deliverables:

1. Independent coordinator_launch behavior-test crate with only its needed fixture dependencies.
2. Old/new libtest identity comparison, configured-input proof, required Clippy/tests and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/tests/coordinator_launch.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/src/coordinator_tests/mod.rs`
- `tools/boss/engine/core/src/coordinator_tests/{dispatch,claimed_dispatch,execution_*,launch_*,pre_*,progression_*,review_*,revision_*,spawn_failures*,automation,unverified_local_workers}.rs` (~14 files)

Estimated size: ~22 files / ~1200 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Split app question and project-plan tests

Separate proposal questions, prerequisites, decisions and plan handling, including nested regression modules. Preserve helper-sharing between related question tests inside this suite. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 10–18 seconds from app_test execution, at most that reduction in the largest action and 0–18 seconds on the critical path. Question/plan tests gain suite-local cache invalidation; shared WorkDb/protocol edits still rebuild their actual consumers.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent proposal_questions test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/proposal_questions.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/proposals.rs`
- `tools/boss/engine/app/src/app/tests/proposals/{chore_questions*,prerequisites*,question_fixture,multiple_choice,gated_answer,answer_latency,decision_notifications,stop_worker_answer,dismissal,project_plans*,gatekeeper_supersession}.rs` (~13 files)

Estimated size: ~21 files / ~1250 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split remaining public app policy tests

Complete the ninth app behavior cohort from the census: numbered RPC tests, trust/authorization, flags, automation payloads, task notices and remaining public cases. The census supplies exact ownership; private inline cases stay with their owner and are explicitly counted, never silently dropped. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 10–18 seconds from app_test execution; largest-action reduction is at most 18 seconds and critical-path saving 0–18 seconds. Public policy-test edits stop invalidating production app; genuine private tests stay counted, and WorkDb/protocol exposure is not removed.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent policy_rpc test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/policy_rpc.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/{t0*,trust_authorization,feature_flags,automation_payloads,task_*,guardrail_events,approval_prompt,blocking_dialog}.rs` (~16 files)

Estimated size: ~23 files / ~1400 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app coordinator conversation tests

Separate coordinator chat/history/reset and background handoff/confinement tests. Reuse the existing nested coordinator_reset modules and their shared fixture rather than creating new coordinator abstractions. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 8–15 seconds from app_test execution; the largest remaining action can fall by up to 15 seconds and the critical path by 0–15 seconds. Conversation-test edits stop rebuilding unrelated app tests; coordinator/WorkDb/protocol dependencies remain real.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent coordinator_conversation test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/coordinator_conversation.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/{coordinator_*,bg_coordinator_handoff_sync,background_confinement}.rs` (~10 files)
- `tools/boss/engine/app/src/app/tests/coordinator_reset/*.rs` (~5 files)

Estimated size: ~22 files / ~1200 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Split app review and service RPC tests

Separate review-guide/status and service RPC cases, including credentials, attachments, health, feature-backed service responses and spoke projections. Retain genuine socket tests as positive controls for production composition. Use the shared test API, preserve private invariants and request routing, and leave unchanged source paths in place. Parallel cohort PRs preserve shared fixture/BUILD edits at merge time.

Projected effect: remove 8–15 seconds from app_test execution, yielding at most 15 seconds largest-action reduction and 0–15 seconds critical-path saving. Service RPC test changes become suite-local; this is not isolation from WorkDb/protocol changes.

Prerequisite consumed: app-test-support and its opaque server API from Share app fixtures and split frontend session tests; no sibling suite output is required.

Task kind: project_task

Major deliverables:

1. Independent review_service_rpc test crate and only the necessary exercised fixture hooks.
2. Source/test-identity parity, configured source exclusion, Clippy/test evidence and decreased app budget.

Likely changed files:

- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/test_api.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/engine/app/tests/review_service_rpc.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/src/app/tests/{review_*,pr_status,credentials,attachments,engine_health_report,engine_pool_config,context,spoke_projection,frontend_metrics}.rs` (~13 files)

Estimated size: ~20 files / ~1350 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share app fixtures and split frontend session tests

### Extract run cost capture compilation owner

Separate transcript parsing/capture from WorkDb and hub path/persistence adapters. Reuse transcript-tail and cost-report. Keep the upper persistence adapter and original callers exercised, preserving capture and settlement semantics. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 4–12 seconds from engine_lib_test and about 2–5 seconds from runtime execution; largest-action reduction is at most 12 seconds and critical-path saving 0–12 seconds. Parser/capture actions must survive WorkDb implementation edits because persistence adapters stay above them. Protocol changes can still reach real value-type consumers; any claimed absence must be proved transitively.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/run-cost-capture/BUILD.bazel`
- `tools/boss/engine/run-cost-capture/Cargo.toml`
- `tools/boss/engine/run-cost-capture/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/core/src/run_cost/{active_time,context_shape,native,tool_classes}.rs` (~4 files)
- `tools/boss/engine/core/src/run_cost_adapter.rs`
- `tools/boss/engine/cost-report/BUILD.bazel`
- `tools/boss/engine/transcript-tail/BUILD.bazel`

Estimated size: ~21 files / ~1450 changed lines

Reasoning: Large: the first storage-independent production extraction establishes adapter/type ownership while keeping parsing, capture and persistence behavior exercised.

Scope: in-scope

Effort: large

Dependencies: Enforce engine compilation ownership and growth budgets

### Extract reporting RPC handlers from app

Extract cost/history/attention reporting behind a small typed request context and response publisher that does not depend on ServerState or runtime. Reuse report services and WorkDb rather than adding a generic service abstraction. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 5–12 seconds from app/app_test execution; largest-action reduction is at most 12 seconds and critical-path saving 0–12 seconds. Reporting still depends on WorkDb and protocol, so it does not narrow those invalidators. It removes runtime as a predecessor, allowing reporting compilation alongside runtime after shared dependencies, and narrows reporting-only edits to that owner and real consumers.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/rpc-reporting/BUILD.bazel`
- `tools/boss/engine/rpc-reporting/Cargo.toml`
- `tools/boss/engine/rpc-reporting/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/{cost,history,attention_report,handler_helpers}.rs` (~4 files)
- `tools/boss/engine/rpc-reporting/src/context.rs`
- `tools/boss/engine/usage-report/BUILD.bazel`
- `tools/boss/engine/work-db/BUILD.bazel`

Estimated size: ~19 files / ~1450 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets

### Extract worker settings compilation owner

Extract worker_setup and its five submodules, directly reusing driver, execution-runner and ssh contracts. Keep its private tests with the new owner and establish a storage-independent compile closure. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 3–10 seconds from engine_lib_test and about 1–3 seconds from runtime execution; largest-action improvement is bounded by 10 seconds and critical-path saving by 0–10 seconds. The new owner must exclude WorkDb from its configured compile closure, directly addressing that frequent invalidator; protocol can still propagate through driver contracts.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/worker-settings/BUILD.bazel`
- `tools/boss/engine/worker-settings/Cargo.toml`
- `tools/boss/engine/worker-settings/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/worker_setup.rs`
- `tools/boss/engine/core/src/worker_setup/*.rs` (~5 files)
- `tools/boss/engine/core/src/worker_setup_tests/mod.rs`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/execution-runner/BUILD.bazel`

Estimated size: ~22 files / ~1200 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets

### Split conflict reconciliation behavior tests

Transfer public conflict-watch behavior to a separate suite. Add only an exercised observation/sweep hook where needed; genuinely private algorithm tests stay with their owning module and remain counted in the residual unit budget. Re-root existing files rather than relocating them; preserve helper semantics and assertions. Parallel cohort PRs preserve shared BUILD/root edits at merge time.

Projected effect: remove 4–10 seconds from engine_lib_test execution for public cases, with at most that largest-action reduction and 0–10 seconds critical-path saving. Private cases retained in the owner are excluded from this forecast. Public conflict-test edits become suite-local; WorkDb/protocol exposure remains.

Prerequisite consumed: engine-test-support and its fixture-alias contract from Share engine fixtures and split coordinator admission tests; no other cohort output is required.

Task kind: project_task

Major deliverables:

1. Independent conflict_reconciliation behavior-test crate with only its needed fixture dependencies.
2. Old/new libtest identity comparison, configured-input proof, required Clippy/tests and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/tests/conflict_reconciliation.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/src/conflict_watch.rs`
- `tools/boss/engine/core/src/conflict_watch_tests/mod.rs`
- `tools/boss/engine/core/src/conflict_watch_tests/*.rs` (~12 files)

Estimated size: ~20 files / ~1250 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Split storage review orchestration tests

Create the review/evidence orchestration suite and transfer the remaining non-scale storage integration cases. Share seeding helpers through engine-test-support. Preserve any scale-test changes already merged by their separate owner. Re-root existing files rather than relocating them; preserve helper semantics and assertions. Parallel cohort PRs preserve shared BUILD/root edits at merge time.

Projected effect: remove 5–10 seconds from engine_lib_test execution; largest-action reduction is at most 10 seconds and critical-path saving 0–10 seconds. Review-fixture/test edits no longer enter runtime inputs; no cache isolation from actual WorkDb/protocol changes is claimed.

Prerequisite consumed: engine-test-support and its fixture-alias contract from Share engine fixtures and split coordinator admission tests; no other cohort output is required.

Task kind: project_task

Major deliverables:

1. Independent storage_review behavior-test crate with only its needed fixture dependencies.
2. Old/new libtest identity comparison, configured-input proof, required Clippy/tests and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/tests/storage_review.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/src/storage_orchestration_tests/mod.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/{queue_*,rereview_*,review_*,stalled_*}.rs` (~12 files)

Estimated size: ~20 files / ~1100 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Extract live status runtime compilation owner

Separate live status processing and refresh observations using the existing broadcaster/resolver interfaces. Keep app/runtime composition and refresh scheduling behavior unchanged and prove there is no upward dependency. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 3–8 seconds from engine_lib_test and about 1–4 seconds from runtime execution; largest-action reduction is at most 8 seconds and critical-path saving 0–8 seconds. Status implementation edits no longer rebuild sibling production owners. No immunity from WorkDb or protocol through live-state/driver dependencies is claimed without configured-closure proof.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/live-status-runtime/BUILD.bazel`
- `tools/boss/engine/live-status-runtime/Cargo.toml`
- `tools/boss/engine/live-status-runtime/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/live_status_loop.rs`
- `tools/boss/engine/core/src/live_status.rs`
- `tools/boss/engine/core/src/worker_refresh_liveness.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/live-worker-state/BUILD.bazel`
- `tools/boss/engine/utility-model/BUILD.bazel`

Estimated size: ~19 files / ~1300 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets

### Split storage lifecycle orchestration tests

Create the lifecycle/automation/storage-service suite from the existing public WorkDb orchestration tests. Preserve explicit file-backed seeding and transaction behavior; use existing fixture operations instead of exposing the connection lock. Re-root existing files rather than relocating them; preserve helper semantics and assertions. Parallel cohort PRs preserve shared BUILD/root edits at merge time.

Projected effect: remove 4–8 seconds from engine_lib_test execution, with 0–8 seconds of critical-path saving and at most that reduction in the largest action. Lifecycle-test edits become suite-local; WorkDb/protocol edits still rebuild this real storage-consumer suite.

Prerequisite consumed: engine-test-support and its fixture-alias contract from Share engine fixtures and split coordinator admission tests; no other cohort output is required.

Task kind: project_task

Major deliverables:

1. Independent storage_lifecycle behavior-test crate with only its needed fixture dependencies.
2. Old/new libtest identity comparison, configured-input proof, required Clippy/tests and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/tests/storage_lifecycle.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/src/storage_orchestration_tests/mod.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/{automation_*,board_*,cost_report,experiment_*,host_*,persona_*,project_*,work_item_*}.rs` (~9 files)

Estimated size: ~17 files / ~1100 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Split completion and merge adapter tests

Re-root the existing completion and merge-poller integration module trees as one bounded service-adapter suite. Keep the real runtime adapters under test and their existing lower-service feature variants; no production source is included in the test root. Re-root existing files rather than relocating them; preserve helper semantics and assertions. Parallel cohort PRs preserve shared BUILD/root edits at merge time.

Projected effect: remove 3–7 seconds from engine_lib_test execution, yielding at most 7 seconds off the largest action and 0–7 seconds off the critical path. Adapter-test-only edits become local to this suite; lower-service, WorkDb and protocol changes remain legitimate inputs.

Prerequisite consumed: engine-test-support and its fixture-alias contract from Share engine fixtures and split coordinator admission tests; no other cohort output is required.

Task kind: project_task

Major deliverables:

1. Independent completion_merge behavior-test crate with only its needed fixture dependencies.
2. Old/new libtest identity comparison, configured-input proof, required Clippy/tests and lower legacy source ceilings.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/tests/completion_merge.rs`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/src/completion_integration_tests/mod.rs`
- `tools/boss/engine/core/src/merge_poller_integration_tests/mod.rs`
- `tools/boss/engine/core/src/{completion_integration_tests,merge_poller_integration_tests}/*.rs` (~10 files)

Estimated size: ~18 files / ~1100 changed lines

Reasoning: Medium: this applies the established fixture/re-rooting pattern to one existing behavior cohort; the estimate includes its import edits, focused hook extensions, BUILD wiring and parity checks. No new subsystem or mass move.

Scope: in-scope

Effort: medium

Dependencies: Share engine fixtures and split coordinator admission tests

### Extract coordinator usage compilation owner

Extract usage processing after run-cost capture, injecting prepared transcript paths and usage facts at the existing coordinator callers. Keep DB persistence dependencies explicit rather than falsely advertising storage independence. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 2–6 seconds from engine_lib_test and about 1–3 seconds from runtime execution, with at most 6 seconds off the largest action and 0–6 seconds critical-path saving. The small run-cost-capture predecessor limits parallelism, so do not add their savings. Usage edits leave unrelated owners cached; WorkDb/protocol coupling remains where persisted usage requires it.

Prerequisite consumed: the run-cost-capture API; no other library or suite extraction gates this owner.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/coordinator-usage/BUILD.bazel`
- `tools/boss/engine/coordinator-usage/Cargo.toml`
- `tools/boss/engine/coordinator-usage/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/coordinator_usage.rs`
- `tools/boss/engine/core/src/coordinator_usage/*.rs` (~5 files)
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/bg_coordinator.rs`

Estimated size: ~21 files / ~1300 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Extract run cost capture compilation owner

### Extract RPC session queue compilation owner

Extract queue, sink and broker ownership from session_queue with only the envelope and metric contracts they need. Preserve reserved reply capacity, fanout ordering and backpressure; sockets and server state remain composition callers. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 2–6 seconds from app/app_test execution, with at most 6 seconds off the largest action and 0–6 seconds critical-path saving. Queue compilation becomes independent of WorkDb/runtime; protocol envelope changes still rebuild it. Shared queue/fixture costs must be counted once, not subtracted again per suite.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/rpc-session-queue/BUILD.bazel`
- `tools/boss/engine/rpc-session-queue/Cargo.toml`
- `tools/boss/engine/rpc-session-queue/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/session_queue.rs`
- `tools/boss/engine/app/src/app/session_write.rs`
- `tools/boss/engine/app/src/app/session_end.rs`
- `tools/boss/engine/app/src/app/frontend_metrics.rs`
- `tools/boss/engine/app/src/app/tests/{session_sink_queue,session_snapshot_queue}.rs` (~2 files)
- `tools/boss/engine/rpc-session-queue/src/tests.rs`

Estimated size: ~18 files / ~1400 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets

### Extract work catalog RPC handlers from app

Extract product/project/idea/dependency/design-document handlers behind an owned context and publication callbacks. Preserve DB mutation-before-publication and existing response revisions; this crate still legitimately depends on WorkDb and protocol. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 2–6 seconds from app/app_test execution, with at most 6 seconds off the largest action and 0–6 seconds critical-path saving. Catalog still depends on WorkDb/protocol: for those common edits this is parallelism and smaller action size, not cache isolation. Catalog implementation edits leave unrelated handler owners cached.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/rpc-work-catalog/BUILD.bazel`
- `tools/boss/engine/rpc-work-catalog/Cargo.toml`
- `tools/boss/engine/rpc-work-catalog/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/{products,projects,ideas,dependencies,design_docs,handler_helpers}.rs` (~6 files)
- `tools/boss/engine/rpc-work-catalog/src/context.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/design-docs/BUILD.bazel`

Estimated size: ~21 files / ~1450 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets

### Extract RPC read admission compilation owner

Extract the existing admission/diagnostics module family without changing limits or deadlines. Leave request classification at the protocol adapter where needed, and exercise the extracted permit behavior through the app connection path. Establish the new compile owner over declared existing source paths, re-export compatibility paths downward, and land an exercising production caller and private-test target together. Update the ratchet and prove minimal visibility; do not bundle physical relocation.

Projected effect: remove 1–4 seconds from app/app_test execution, with at most 4 seconds off the largest action and 0–4 seconds critical-path saving. A WorkDb edit must not invalidate the new admission owner; protocol classification remains an upper adapter if needed. This is a small, high-confidence cache cut rather than the dominant latency win.

Prerequisite consumed: the baseline ownership map and mandatory guard/ratchet; no suite migration or sibling library output is required.

Task kind: project_task

Major deliverables:

1. Focused library and private-test compilation with minimal compile dependencies and matching Cargo/Bazel roots.
2. Behavior/Clippy tests, configured dependency-boundary evidence and lower app/runtime owning-source budgets.

Likely changed files:

- `tools/boss/engine/rpc-read-admission/BUILD.bazel`
- `tools/boss/engine/rpc-read-admission/Cargo.toml`
- `tools/boss/engine/rpc-read-admission/src/lib.rs`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/read_admission.rs`
- `tools/boss/engine/app/src/app/read_admission/*.rs` (~6 files)
- `tools/boss/engine/app/src/app/frontend_connection.rs`

Estimated size: ~18 files / ~1100 changed lines

Reasoning: Medium: one bounded production owner and its thin callers; import/interface changes and private-unit tests fit the stated estimate without physical relocation.

Scope: in-scope

Effort: medium

Dependencies: Enforce engine compilation ownership and growth budgets

### Verify complete suite ownership and final compile budgets

Perform the cross-suite integration audit after all transfers and library cuts: source-derived old/new test identity reconciliation, configured source and fixture identity checks on Linux and Darwin, and full engine tests plus Clippy. Remove obsolete integration module declarations and unused compatibility fixture hooks only when the census proves they have no owner. Private-unit and feature-enabled variants remain visible and measured; this does not authorize deleting tests.

Projected effect: no additional compiler seconds or cache-hit gains are credited to the audit itself. It verifies the cumulative largest-action, source-input and fixture costs from prior rows and rejects renamed or uncounted residual work. WorkDb/protocol invalidation claims are checked against configured inputs.

Task kind: project_task

Major deliverables:

1. Complete ownership/parity evidence for all transferred and retained tests, jj twins, platform gates, runfiles and real socket composition paths.
2. Final reduced ceilings and removal of stale source declarations, with mandatory guard coverage in normal CI.
3. Full engine test/Clippy results and exact remaining compiler action inventory for performance acceptance.

Likely changed files:

- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/core/tests/compilation_budgets.json`
- `tools/boss/engine/core/tests/credential_compile_boundary_test.py`
- `tools/boss/engine/engine-test-support/src/lib.rs`
- `tools/boss/engine/app-test-support/src/lib.rs`
- `tools/boss/docs/investigations/engine-crate-split-acceptance.md`

Estimated size: ~11 files / ~850 changed lines

Reasoning: This is an independently reviewable integration/coverage audit across the two migrated crate families, not a substitute for tests in each extraction.

Scope: in-scope

Effort: medium

Dependencies: Extract RPC read admission compilation owner, Extract RPC session queue compilation owner, Extract coordinator usage compilation owner, Extract live status runtime compilation owner, Extract reporting RPC handlers from app, Extract work catalog RPC handlers from app, Extract worker settings compilation owner, Split app board and dispatch tests, Split app coordinator conversation tests, Split app probe and progress tests, Split app proposal lifecycle tests, Split app question and project-plan tests, Split app review and service RPC tests, Split app worker pane lifecycle tests, Split completion and merge adapter tests, Split conflict reconciliation behavior tests, Split coordinator launch and review tests, Split coordinator workspace recovery tests, Split remaining public app policy tests, Split storage lifecycle orchestration tests, Split storage review orchestration tests

### Measure ordinary CI after the crate split

Replay the baseline collector on the first 100 qualifying PR jobs over at least seven days, with no special cache settings or synthetic key changes. Compare full and matched cohorts, all remaining Rustc/Clippy variants, cache coverage, worker-seconds and measured critical paths. Record missed targets plainly and update the design if the residual owner is still the bottleneck.

Projected effect: 0 additional compiler seconds saved; this validates the cumulative goals of PR p50 ≤8 minutes, p90 ≤18 minutes and largest Linux engine Rustc median ≤100 seconds against ordinary CI. Report actual critical-path and cache changes by WorkDb/protocol, leaf and test-only edit classes rather than attributing all wins to narrower invalidation.

Task kind: investigation

Major deliverables:

1. Durable before/after evidence against the 8/18-minute job and 100-second largest-action median targets, including sample uncertainty, queues, retries and unknown cache observations.
2. Updated design and acceptance report identifying observed gains versus unmet criteria; no capacity or cache workaround.

Likely changed files:

- `tools/boss/docs/investigations/engine-crate-split-acceptance.md`
- `tools/boss/docs/designs/split-boss-engine-test-and-library-crates-for-parallel-cache-friendly-rust-builds.md`

Estimated size: ~2 files / ~700 changed lines

Reasoning: A genuine CI acceptance campaign is separate from structural PR tests; it cannot be replaced by a simulated benchmark or a cached no-change build.

Scope: in-scope

Effort: medium

Dependencies: Verify complete suite ownership and final compile budgets

Non-blocking merge-order hints:

- Split coordinator workspace recovery tests / Split coordinator launch and review tests: May implement in parallel. If both PRs are ready together, merge Split coordinator workspace recovery tests first because both edit core BUILD/root/source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split coordinator launch and review tests / Split conflict reconciliation behavior tests: May implement in parallel. If both PRs are ready together, merge Split coordinator launch and review tests first because both edit core BUILD/root/source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split conflict reconciliation behavior tests / Split storage review orchestration tests: May implement in parallel. If both PRs are ready together, merge Split conflict reconciliation behavior tests first because both edit core BUILD/root/source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split storage review orchestration tests / Split storage lifecycle orchestration tests: May implement in parallel. If both PRs are ready together, merge Split storage review orchestration tests first because both edit core BUILD/root/source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split storage lifecycle orchestration tests / Split completion and merge adapter tests: May implement in parallel. If both PRs are ready together, merge Split storage lifecycle orchestration tests first because both edit core BUILD/root/source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app worker pane lifecycle tests / Split app probe and progress tests: May implement in parallel. If both PRs are ready together, merge Split app worker pane lifecycle tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app probe and progress tests / Split app proposal lifecycle tests: May implement in parallel. If both PRs are ready together, merge Split app probe and progress tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app proposal lifecycle tests / Split app board and dispatch tests: May implement in parallel. If both PRs are ready together, merge Split app proposal lifecycle tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app board and dispatch tests / Split app question and project-plan tests: May implement in parallel. If both PRs are ready together, merge Split app board and dispatch tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app question and project-plan tests / Split remaining public app policy tests: May implement in parallel. If both PRs are ready together, merge Split app question and project-plan tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split remaining public app policy tests / Split app coordinator conversation tests: May implement in parallel. If both PRs are ready together, merge Split remaining public app policy tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app coordinator conversation tests / Split app review and service RPC tests: May implement in parallel. If both PRs are ready together, merge Split app coordinator conversation tests first because both edit app BUILD/root and fixture hooks; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Extract run cost capture compilation owner / Extract worker settings compilation owner: May implement in parallel. If both PRs are ready together, merge Extract run cost capture compilation owner first because both edit runtime BUILD/root and source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Extract worker settings compilation owner / Extract live status runtime compilation owner: May implement in parallel. If both PRs are ready together, merge Extract worker settings compilation owner first because both edit runtime BUILD/root and source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Extract live status runtime compilation owner / Extract coordinator usage compilation owner: May implement in parallel. If both PRs are ready together, merge Extract live status runtime compilation owner first because both edit runtime BUILD/root and source budgets; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Extract reporting RPC handlers from app / Extract RPC session queue compilation owner: May implement in parallel. If both PRs are ready together, merge Extract reporting RPC handlers from app first because both edit app BUILD/root and request-context wiring; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Extract RPC session queue compilation owner / Extract work catalog RPC handlers from app: May implement in parallel. If both PRs are ready together, merge Extract RPC session queue compilation owner first because both edit app BUILD/root and request-context wiring; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Extract work catalog RPC handlers from app / Extract RPC read admission compilation owner: May implement in parallel. If both PRs are ready together, merge Extract work catalog RPC handlers from app first because both edit app BUILD/root and request-context wiring; the later PR forward-ports earlier changes preservingly. This is merge coordination, not an implementation prerequisite.
- Split app worker pane lifecycle tests / Extract reporting RPC handlers from app: Suite and library lanes may implement in parallel. If concurrent changes affect the same app API, merge the already-ready fixture consumer first, then preserve its hooks in the library wiring; do not gate all library work on completing app cohorts.
- Share engine fixtures and split coordinator admission tests / Extract run cost capture compilation owner: These may implement concurrently after the guard. If both modify runtime fixture aliases, merge the fixture contract first and forward-port it into cost-capture wiring. Shared root manifests/lockfiles alone do not impose ordering.
