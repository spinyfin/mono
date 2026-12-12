# Isolate native credentials to shorten the Boss Rust build path

- Date: 2026-12-02; GitHub storage-boundary implementation recorded 2026-12-11; native-leaf CI experiment recorded 2026-12-12.
- Status: GitHub storage boundary implemented against main `2bf98e9b3457`. Darwin `fastbuild` cache outcomes for a keychain comment edit are recorded below. The 139 s → 115–130 s whole-job forecast against build 30407 is not the current job shape and is not met.
- Source snapshot: `ac975404b35a`; historical census: `64070cc858e7` from Buildkite 30812; implementation base: `2bf98e9b3457`.
- Evidence: 100 merged PRs, 310 completed branch CI jobs, their uploaded execution logs, and the Rust module and Bazel dependency graphs.
- Related: [app/runtime extraction](https://github.com/spinyfin/mono/pull/3448), [native test sharding](../../../../docs/investigations/rust-test-sharding-engine-lib-test.md), [cache investigation](../../../../docs/investigations/nativelink-action-cache-hit-rate-2026-11-23.md).

Changing native credential storage should not invalidate the Rust compilation of runtime or app; this is the central architectural choice. The measured evidence supports removing that dependency, but contradicts the interpretation of build 30812 as sixteen minutes of rustc followed by nine minutes of strictly serial Rust compilation.

## Verdict

Implement two small dependency cuts: inject credential storage into the GitHub tracker, then move all native credential construction above app into the existing small engine façade. Preserve the existing credential behavior, test coverage, and cache configuration.

Do **not** begin another broad engine/test/app relocation on the strength of the console progress timers. The same commit and the same five large Rust action digests took 2.3 minutes in build 30407 and 37.5 minutes in build 30812. The latter contains substantial waiting that a source-count argument does not explain. Under eight minutes remains a real-CI acceptance gate, not a performance result this design has established.

## Goals

- A leaf implementation edit such as `tools/boss/keychain/src/lib.rs` no longer propagates through the large runtime and app Rust compile actions.
- For a qualifying leaf edit, complete `bazel-build-test` in under 480 seconds on real CI, including build, test, setup, and artifact overhead after the job starts. Report Bazel's build/test critical paths separately; exclude Buildkite's wait before job start.
- Choose cuts using action execution times, dependency exposure, and reviewable implementation cost.
- Keep builds and tests equivalent in behavior, supported platforms, optimization, and test membership. Each implementation PR records its measured before/after result.

## Non-goals

- Making protocol or WorkDb schema edits behave like leaf implementation edits: those are genuinely shared contracts.
- Reorganizing all 395 current runtime files or all 217 app files, or removing compatibility re-exports merely for appearance.
- Reducing test optimization, skipping tests, multiplying whole-crate test compiles, changing the cache policy, or tuning worker concurrency without a separate measured cause.
- Promising a universal eight-minute bound during an executor outage or unexplained action replay. Such a run still fails the project's elapsed-time acceptance criterion; it must be explained and resolved, not discarded from the results.
- Changing credential locations, entitlements, token serialization, GitHub fallback behavior, or Trunk environment-variable precedence.

## Evidence and method

This study **compares** credential inversion, cohesive subsystem extraction, external test crates, and an additional app split. The later implementation measurements validate the selected boundary and elapsed-time claim; they are not substitutes for this comparison.

### Reproducible sample

The PR cohort is the latest 100 merges as of 2026-12-02 06:26:52 UTC, starting at 2026-11-30 10:08:10 UTC. Fetch 200 merged PRs with `gh pr list -R spinyfin/mono --state merged --search 'sort:updated-desc' --limit 200 --json number,mergedAt,mergeCommit,headRefName,headRefOid,files`, then sort by `mergedAt` and retain 100. Sorting by creation order would give a different and incorrect cohort.

The frozen PR numbers are:

```text
2907 3240 3830 3837 3849 3872 3894 3899 3902 3905 3906 3944 3951 3954 3955 3958 3959 3961 3969 3973
3974 3975 3976 3977 3978 3979 3980 3981 3982 3983 3984 3985 3986 3987 3988 3989 3990 3991 3992 3993
3995 3996 3997 3998 3999 4000 4001 4002 4004 4005 4006 4007 4008 4009 4010 4011 4013 4014 4016 4017
4020 4023 4024 4025 4026 4028 4030 4031 4032 4035 4036 4037 4038 4039 4040 4041 4042 4043 4045 4046
4048 4049 4050 4051 4052 4053 4054 4057 4058 4059 4060 4061 4062 4063 4066 4070 4071 4072 4073 4074
```

Enumerate `bk api '/pipelines/mono/builds?per_page=100&page=N'`, pages 1–15, ending at build 30877 at collection time. Match branch name or Buildkite PR id, retain completed passed/failed `bazel-build-test` jobs before each PR's merge, and deduplicate build numbers. This finds 309 jobs for 99 PRs. PR #3872's GitHub status points to [build 28866](https://buildkite.com/flunge/mono/builds/28866), adding the hundredth PR and the 310th job. These are branch builds, not merge-queue or periodic-main builds. Older attempts outside the enumerated window are not claimed as exhaustive.

For each job, list `/pipelines/mono/builds/<build>/jobs/<job>/artifacts?per_page=100`, select `bazel-execlogs/**/*.bin.zst`, and download each selected artifact with `bk artifacts download <artifact-id>`. All selected downloads were completed and decoded. Build 30663 failed without an execution log; it remains in the denominator, with unknown action membership, rather than counting as a cache hit. The other 309 jobs supply logs.

Decode the Zstandard stream of length-delimited `ExecLogEntry` messages using [Bazel 9.3.3's schema](https://github.com/bazelbuild/bazel/blob/9.3.3/src/main/protobuf/spawn.proto). For each Rust action retain target, mnemonic, output/configuration, action digest, `cache_hit`, runner, exit code, and `metrics.{execution_wall_time,total_time,queue_time,start_time}`. Decode protobuf durations as signed seconds/nanoseconds; a few tiny negative queue values are clock artifacts, not enormous waits. Compare output paths to separate Darwin and Linux configurations. The analysis used temporary files only; it did not change a build input or run an uncached build.

**Counting rules:** a rebuild is a successful Rust spawn with `cache_hit=false`, once per PR for incidence and once per spawn for timing distributions. Cache-hit metrics may describe a historical execution and are excluded. Actions answered by Bazel's output-base action cache are absent, so absence alone is not proof of a hit. Across the jobs there were 30,907 successful uncached Rust spawns, including tools and unrelated crates.

### The reported long build is not sixteen minutes of rustc

[Build 30812](https://buildkite.com/flunge/mono/builds/30812#01a23522-c49b-4a17-b388-ff65c697ddbe), commit `64070cc858e7`, has the following measured phases:

| Phase          | Elapsed seconds | Bazel critical-path seconds |
| -------------- | --------------: | --------------------------: |
| Tool bootstrap |           8.671 |                        1.82 |
| Main build     |       2,032.222 |                    2,027.98 |
| Tests          |         170.977 |                      166.28 |
| Whole job      |       2,248.513 |      Not a Bazel invocation |

Its `02-build.bin.zst` artifact is `01a23545-2a51-4353-9060-e946013e7a21`. The five large actions report:

| Rust action                 | Execution seconds | Recorded queue seconds | Spawn total seconds |
| --------------------------- | ----------------: | ---------------------: | ------------------: |
| `core:runtime`              |            46.543 |                139.455 |             190.818 |
| `core:runtime_test_support` |            78.231 |                131.107 |             214.917 |
| `core:engine_lib_test`      |           105.881 |                139.449 |             257.458 |
| `app:app`                   |           110.221 |                 71.396 |             187.755 |
| `app:app_test`              |           136.977 |                 71.787 |             218.082 |

The console reports `engine_lib_test ... 928s ... (3 actions, 0 running)`, then a scheduling phase, then approximately 106 seconds of execution. Runtime and its unit test overlap; app and app test start 1.625 seconds apart and overlap. `spoke-adapter:integration_test` is a separate 13.712-second execution, not a dependency edge from `engine_lib_test` into app. A sequence of labels in the console is not the action DAG.

The interval before the recorded spawn totals is unresolved by compact logs. Do not assign it to rustc, silently subtract it from job time, or claim that recorded remote queues were negligible. A profile and remote request/scheduler timing are needed to distinguish client admission, cache lookup/input handling, remote admission, and retries for that interval.

An additional control is stronger than source-count speculation: [build 30407](https://buildkite.com/flunge/mono/builds/30407) completed the **same commit** in **139.348 seconds**, also with Darwin Rust outputs. The five action digests above are byte-for-byte equal across the two builds; all five ran remotely in both. For example, runtime's digest is `45bdb1cd202f4c5085d0ea00d43211a19ca6ca3ba2e816187e91f63585e107b9`. Keychain and WorkDb also have equal digests, but were cache hits in 30407 and executions in 30812.

Thus this pair does **not** demonstrate source invalidation. Equal action keys do not by themselves establish equal cache service/namespace availability or explain a second execution. No cache defect, eviction, or namespace difference is established here. The earlier [cache investigation](../../../../docs/investigations/nativelink-action-cache-hit-rate-2026-11-23.md) found no repeated completed action in its November 23 sample; that result must not be generalized to this later pair. Keep trusting valid cached results and investigate the discrepancy through the genuine CI path.

Reconstructing Rust producer/output-to-input edges gives a **76.312-second execution-weighted longest recorded Rust chain** in 30407: `github_tracker → runtime → app → engine_lib → control_verbs_test`. In 30812 it is **367.719 seconds**: `spoke_v1_proto → protocol-spoke → host-execution → work-db → live-worker-state → completion → runtime → app → engine_lib → cli:harness → repo_resolution_test`. Give cache-hit actions zero execution weight. This is a computation-only DAG model, excluding non-Rust actions and waiting, not a replacement for Bazel's measured critical path. It identifies the serial production-library route and terminal test links; the large runtime unit test is a parallel branch, not its predecessor. The outlier also executes unrelated shared dependencies, so a native credential cut cannot be credited with all of its elapsed time.

### Per-crate CI execution times

These are measured seconds for successful uncached actions, including linking within a Rustc action. `n` counts executions, not PRs. The 95th percentile uses nearest rank. Different host load and both configurations are intentionally visible.

| Action                   | Linux n / median / p95 / max  | Darwin n / median / p95 / max  |
| ------------------------ | ----------------------------- | ------------------------------ |
| Runtime                  | 121 / 20.17 / 40.61 / 58.30   | 102 / 44.63 / 86.06 / 115.09   |
| Runtime fixture library  | 121 / 19.59 / 37.32 / 46.01   | 110 / 40.79 / 84.69 / 116.38   |
| Runtime unit-test binary | 121 / 61.79 / 145.60 / 204.43 | 110 / 95.02 / 176.13 / 269.27  |
| App                      | 124 / 33.95 / 69.28 / 94.20   | 106 / 62.88 / 110.51 / 154.93  |
| App unit-test binary     | 124 / 78.79 / 164.96 / 189.53 | 114 / 105.44 / 193.25 / 411.11 |
| `engine_lib` façade      | 124 / 0.07 / 0.24 / 0.49      | 105 / 4.83 / 18.17 / 20.19     |

Seven concrete PR-build observations give the job-level context. The five action columns are execution seconds; `—` means no successful uncached action was observed, not an inferred execution of zero seconds.

| Build / PR                                                      | Runtime | Fixture | Runtime test |    App | App test | Build / test critical path | Whole job |
| --------------------------------------------------------------- | ------: | ------: | -----------: | -----: | -------: | -------------------------- | --------: |
| [30407](https://buildkite.com/flunge/mono/builds/30407) / #4014 |   12.84 |   19.15 |        45.98 |  23.02 |    38.32 | 91.44 / 22.58              |    139.35 |
| [30261](https://buildkite.com/flunge/mono/builds/30261) / #4014 |   21.09 |   21.12 |        43.75 |  24.75 |    67.04 | 111.89 / 320.52            |    480.45 |
| [30661](https://buildkite.com/flunge/mono/builds/30661) / #4020 |   20.21 |   21.07 |        62.05 |  29.87 |    99.42 | 184.95 / 97.34             |    320.31 |
| [30673](https://buildkite.com/flunge/mono/builds/30673) / #4060 |   43.68 |   41.48 |       104.31 |  46.78 |    91.85 | 599.60 / 138.89            |    794.28 |
| [30753](https://buildkite.com/flunge/mono/builds/30753) / #4074 |   27.89 |   41.02 |       154.36 |  94.20 |    97.71 | 178.11 / 42.66             |    241.37 |
| [30778](https://buildkite.com/flunge/mono/builds/30778) / #4062 |       — |       — |            — |  47.28 |   101.63 | 123.03 / 356.62            |    525.50 |
| [30812](https://buildkite.com/flunge/mono/builds/30812) / #4014 |   46.54 |   78.23 |       105.88 | 110.22 |   136.98 | 2,027.98 / 166.28          |  2,248.51 |

PR #4014's six observed jobs took 824.34, 480.45, 342.49, 190.18, 139.35, and 2,248.51 seconds. Its only Rust edit is keychain comments, but it also changes signing scripts and build configuration. Neither that PR nor the same-key replay is a controlled single-input experiment. Test execution can also dominate: builds 30261 and 30778 spend over five minutes in the test critical path. Removing compile work cannot be credited with removing that time.

### Reverse dependency exposure across 100 PRs

Map each changed `.rs`, `Cargo.toml`, `BUILD.bazel`, or `.bzl` file to its nearest crate manifest, counting a crate once per PR; core's nested runtime manifest belongs to the runtime group. Obtain the source snapshot's graph with `bazel query 'deps(//tools/boss/engine/core:engine_lib_test) union deps(//tools/boss/engine/app:app_test)' --output=xml`. Follow **compile dependencies** (`deps`, `proc_macro_deps`, and inherited `crate`), not arbitrary `data` edges, when classifying upstream crates. Runtime's closure has 99 repository labels and app's 104, including their roots.

The following table separates possible causes from observed association. Counts overlap because a PR can change several crates. A changed upstream crate provides an invalidation path; bytes unchanged after compilation can still preserve a downstream cache hit. Conversely, rebases, configuration changes, other edits, and equal-key replay can cause a rebuild in a PR that did not edit that crate. These logs cannot honestly assign a unique cause to every execution.

| Changed crate/group                                                                 | PRs touching it | Compile path to runtime / app | PRs with runtime test / app test rebuilt |
| ----------------------------------------------------------------------------------- | --------------: | ----------------------------- | ---------------------------------------- |
| `engine/work-db`                                                                    |              44 | Yes / yes                     | 44 / 44                                  |
| `engine/core` (runtime, fixtures, entry points)                                     |              40 | Runtime members / yes         | 38 / 38                                  |
| `engine/app`                                                                        |              30 | No / self                     | 27 / 30                                  |
| `protocol`                                                                          |              23 | Yes / yes                     | 23 / 23                                  |
| `engine/completion`                                                                 |              14 | Yes / yes                     | 14 / 14                                  |
| `engine/execution-runner`                                                           |              14 | Yes / yes                     | 14 / 14                                  |
| `cli`                                                                               |              13 | No / no                       | 13 / 13                                  |
| `engine/merge-poller`                                                               |              12 | Yes / yes                     | 12 / 12                                  |
| `engine/feature-flags`                                                              |              10 | Yes / yes                     | 10 / 10                                  |
| `engine/driver`, `engine/pr-review`, `engine/storage-values`, `engine/usage-report` |          9 each | Yes / yes                     | 9 / 9 each                               |
| `checkleft`                                                                         |               7 | No / no                       | 2 / 2                                    |
| `engine/dispatch`, `engine/progression-brief`                                       |          6 each | Yes / yes                     | 6 / 6 each                               |
| `engine/observation-contracts`                                                      |               5 | Yes / yes                     | 5 / 5                                    |
| `engine/network-verification`, `engine/utils`                                       |          3 each | Yes / yes                     | 3 / 3 each                               |
| `bossctl`                                                                           |               3 | No / no                       | 3 / 3                                    |
| `repobin`                                                                           |               3 | No / no                       | 1 / 1                                    |
| `keychain`                                                                          |               1 | Yes / yes                     | 1 / 1                                    |

The 27 runtime rebuilds accompanying app edits do not reverse the dependency direction: app is not upstream of runtime. The app-only PR #4062, for example, rebuilt app without runtime in build 30778. Likewise the CLI association is not evidence that CLI source causes runtime compilation.

For completeness, the remaining changed crates are `lib/rust/bazel_support` (2 PRs, runtime/app test observed 1/1), and `lib/rust/workspace_procs`, `agent-host`, `engine/coordinator-chat`, `engine/driver-quota`, `engine/proposal-validation`, `engine/stdout-progress`, `engine/work-navigator`, and `cube` (2 each, observed 2/2). The one-PR groups are `backoff`, `client`, `engine/blocked-pr-diagnosis`, `engine/driver-home-retention`, `engine/effort`, `engine/host-load`, `engine/live-status-redact`, `engine/spoke-custody`, `engine/spoke-hub`, `engine/task-scope`, `engine/worker-bin`, `engine/worker-policy`, `github`, and `protocol-spoke` (observed 1/1 each). Paths are under `tools/boss/` except the explicit `lib/rust/` paths, `tools/cube`, `tools/repobin`, and `tools/checkleft`. Cube, client, and blocked-pr-diagnosis have no compile path to either large library; worker-policy reaches app only. The others reach both.

Across the cohort, at least one rebuild was observed for runtime in **73 PRs**, its fixture library and unit test in **75**, app and the façade in **76**, and app test in **78**. Source-file membership in the current full Bazel dependency graph finds runtime exposure in 66 PRs and app exposure in 69; these are structural snapshot counts, not exact historical cache-miss causes. Twenty-three PRs have none of the counted Rust/build-file edits. These distinctions prevent turning reverse-dependency fan-in into a claim that all 78 rebuilds had the same cause.

**Priority implication:** WorkDb and protocol are the frequent sources of genuine shared invalidation. Keychain is rare, but its behavior is an implementation detail with a small removable boundary and is the named leaf acceptance case. Isolating it is a bounded first cut, not a claim to eliminate most rebuilds in the 100-PR cohort.

### What the 384 files actually contain

Read the exact sources at `64070cc858e7`, parse Rust syntax, and follow `mod` declarations, inline modules, and `#[path]` attributes from each crate root. Propagate `#[cfg(test)]` and the existing `any(test, feature = "test-support")` gate through the module tree. This accounts for every file in the two build globs, with no unresolved module or parser errors. Production reachability is the union across supported platform cfgs. Count physical lines, including comments/blank lines; inline gated-item spans exclude preceding attributes. These are source-size measurements, not a proportional rustc-time model.

| Classification at build 30812                                           | Runtime |     App |
| ----------------------------------------------------------------------- | ------: | ------: |
| Files in the Rust action's source glob                                  |     384 |     212 |
| Files reachable in the production module tree                           |     183 |      97 |
| Separate test-only module files                                         |     200 |     115 |
| Separate fixture-only module files                                      |       1 |       0 |
| Total physical lines                                                    | 224,918 | 119,708 |
| Lines in separate test-only files                                       | 101,797 |  64,375 |
| Inline test/fixture gated item lines inside production files            |  49,975 |   7,669 |
| Separate fixture lines                                                  |     267 |       0 |
| Remaining lines, including production code and surrounding declarations |  72,879 |  47,664 |

Approximately **67.5% of runtime lines and 60.2% of app lines are test-only/gated spans** by this inventory. The 384 files are not 384 production modules. Nor does a production compile compile all private tests: the glob declares them as inputs, while Rust's cfg gates omit their bodies. `engine_lib_test` compiles the runtime sources again with test bodies; the separate fixture library adds another production-code compile with test-support features but without the private unit suite.

The current snapshot has 395 runtime files (188 production-reachable, 206 test-only, one fixture-only; 234,838 lines) and 217 app files (99 production-reachable, 118 test-only; 121,949 lines). The historical and current totals are deliberately separate.

## Why earlier splits did not remove this path

Earlier work was not uniformly ineffective:

- File splits such as [#2265](https://github.com/spinyfin/mono/pull/2265) and [#2246](https://github.com/spinyfin/mono/pull/2246) improved source-file size while leaving the Rust compilation unit unchanged. They did not claim to create an incremental compilation boundary.
- [Native sharding #2118](https://github.com/spinyfin/mono/pull/2118) removed four full cfg(test) compiles in favor of one compile and parallel executions. Its recorded improvement is real. Increasing shard count again only changes execution partitioning; separate filtered whole-crate targets would recreate the old problem.
- [WorkDb #3429](https://github.com/spinyfin/mono/pull/3429), [dispatch #3438](https://github.com/spinyfin/mono/pull/3438), [completion #3440](https://github.com/spinyfin/mono/pull/3440), and [merge polling #3445](https://github.com/spinyfin/mono/pull/3445) created real crate boundaries. They remain upstream of runtime and app because those consumers use their implementations and types. Editing an extracted dependency therefore still reaches the large consumers.
- [App extraction #3448](https://github.com/spinyfin/mono/pull/3448) explicitly measured app edits leaving runtime cached, while dispatch, completion, and WorkDb edits continued through runtime and app. It reported 300 runtime and 170 app source inputs then; growth to 395 and 217 is another reason not to reuse its old absolute timings. The existing four-line façade is not today's expensive crate.
- The tracker extraction already introduced `ExternalTracker`, but placed credential resolution and `KeychainTokenStore` in the same crate as that trait. Runtime imports that crate, which imports native keychain code. A trait inside a crate that still depends on its implementation does not isolate that implementation at compile time.

Re-exports explain API coupling, but deleting re-exports alone would not remove these edges: actual runtime consumers still need the extracted services. There is no recorded decision in the examined extraction evidence that these boundaries guarantee an eight-minute leaf-edit job. Treat that performance requirement as new, rather than inventing a lost earlier rationale.

## Alternatives considered

| Approach                                                                   | Checkable benefit                                                                                                                     | Cost and reason not selected for the first cuts                                                                                                                                                                                                                                                                                                                                                                                                                       |
| -------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Extract another cohesive runtime service, with its tests                   | Reduces the residual compile size and isolates edits to unrelated services; existing completion/dispatch extractions demonstrate this | Does not remove the only `runtime → github_tracker → keychain` path unless that service owns the path. WorkDb remains shared. A wholesale tracker/reconciler move is much larger than replacing its storage dependency.                                                                                                                                                                                                                                               |
| Move private unit tests into external test crates                          | Avoids compiling production bodies in a test crate and enables independent test compiles                                              | Runtime has about 152,000 test/gated lines and private access throughout; relocating all of them is not one 25-file/1,500-line PR. Source inclusion of `lib.rs` would still compile the whole runtime. Genuine extraction needs a bounded public/test-support contract per subsystem and test-name preservation. Existing external integration tests remain valid precedent; this rejects a wholesale migration as the first response, not external tests in general. |
| Split app into handler crates                                              | Can parallelize compilation and isolate handler edits; #3448 proves that an actual crate split helps its own edit class               | `ServerState` and startup composition join many handlers. New handlers that still depend on runtime retain this leaf path. App's measured median action is 34/63 seconds, not nine minutes; removing its credential dependency is cheaper than moving its 217 files.                                                                                                                                                                                                  |
| Move native construction only to a trait, leaving that trait in `keychain` | Improves runtime substitution in tests                                                                                                | The compile dependency still includes native keychain implementation. The existing `KeystoreBackend` demonstrates this exact limitation. Move the contract below both sides.                                                                                                                                                                                                                                                                                          |
| Depend on a broad façade from every new crate                              | Preserves old import spelling                                                                                                         | Recreates the forbidden upward dependency. The existing façade is appropriate for executables/compatibility consumers, but extracted implementation libraries must not depend on it.                                                                                                                                                                                                                                                                                  |

These broad relocations are rejected for this leaf-edit project, not scheduled as speculative deferred tasks. If measured CI after the two cuts identifies a different dominant compilation unit, amend the design with that unit's actual seam and footprint rather than pre-filing an unbounded migration.

## Chosen approach

### Dependency boundary

Arrows below mean **compile-time dependency**, not a request or event flow.

```mermaid
flowchart TD
    F[Small engine facade and entry point] --> A[App]
    F --> K[Native keychain implementation]
    K --> C[Credential storage contract]
    A --> R[Runtime]
    A --> T[Trunk auth policy]
    A --> G[GitHub tracker and OAuth policy]
    R --> G
    G --> C
    T --> C
```

Create `tools/boss/credential-store` as a small lower-level contract crate. Reuse the vocabulary and get/set/delete semantics of `KeystoreBackend`; do not create a second storage backend. Its error surface must not expose `keyring` or Security-framework implementation types. Preserve useful error sources and existing user-visible messages without including secret values. The native `keychain` crate implements the contract and continues to select the same platform backend.

First, make the GitHub OAuth store and credential resolver accept the contract. Keep serialization, authorization persistence before broadcast, disconnect deletion, organization-state handling, and `gh` fallback policy in `github_tracker`. App initially constructs and supplies native stores, so this first PR exercises the new seam in production and removes the native edge from runtime without introducing an unused abstraction.

Second, make `trunk_auth` accept the same contract and move native store creation from app to the small façade/composition boundary. App receives an explicitly constructed credential bundle. Use the existing builder convention for a bundle exceeding five fields. Keep Trunk's environment override and both set/status and API-read paths consistent; today app constructs two stateless stores for those paths, so both must be wired deliberately.

Keep the existing `boss_engine::app::{run, serve, serve_with_merge_probe, serve_with_overrides}` surface through thin façade wrappers. Those wrappers may depend on native keychain code; the large app crate may not. Put added wrapper source outside the runtime source glob, for example `core/bootstrap.rs`, and explicitly include it only in the façade target. Otherwise a new file under `core/src/**/*.rs` would itself invalidate runtime despite the intended dependency cut. Integration callers keep the same entry points and continue exercising the real composition path. App's own unit fixtures receive in-memory storage through its existing override mechanism.

This is dependency injection at an existing composition boundary, not a process-global provider registry and not a new RPC or daemon. There is no feature flag or activation step: each PR's exercised production path takes effect when deployed.

### Load-bearing invariants

1. A native implementation-only edit cannot change the **input closure of runtime, runtime fixture, runtime unit-test, app, or app unit-test Rustc actions**, except the app actions intentionally remain exposed after the first PR. Validate actual action inputs, including inherited test dependencies and fixture aliases; a Rust import search alone is insufficient.
2. The stable storage contract contains no native constructor, native implementation dependency, or implementation-specific error type. Re-exporting that implementation elsewhere must not introduce an upward edge into runtime or app.
3. Full target dependency closure is not compile-input closure. App tests retain `bossctl` in `data`; that tool can legitimately depend on the façade/native backend and cause a test rerun or small relink without recompiling app's test binary. A guard that bans every `bazel query deps(...)` path would reject this valid arrangement.
4. Preserve production and fixture credential semantics, all existing test names/assertions, native test sharding, jj twins, sandboxing, and optimization. Source relocation and test execution are not interchangeable measures of equivalence.
5. Keep visibility to named consumers. A changed contract is expected to rebuild its consumers; the promise applies to the native implementation, not arbitrary public-type changes.

Implement the persistent guard using the existing `genquery` precedent: emit the dependency graph as declared test data and have the test follow compile attributes and check source membership. Do not start nested Bazel commands inside a hermetic test. Independently inspect configured `aquery` Rustc inputs during acceptance; that check catches a macro, fixture alias, or implicit input the unconfigured graph guard missed.

### Expected effect and timing model

These are **engineering projections**, not observed improvements or guarantees. The small-cut forecast uses build 30407's 139-second whole job and 91-second build critical path as a low-wait reference. Removing the 4.805-second tracker and 12.844-second runtime predecessors from its recorded Rust chain suggests about 18 seconds for the first cut; removing the 23.023-second app predecessor suggests another 23 seconds for the second. The ranges retain test/setup overhead and allow a different branch to become critical, rather than subtracting the sum of parallel action times. They assume otherwise reusable dependencies stay reusable; this is explicitly not established for the outlier.

| PR                       | Expected whole `bazel-build-test` before → after on that reference workload | Structural result that must be measured                                                                                           |
| ------------------------ | --------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| GitHub storage boundary  | About 139 s → 115–130 s                                                     | Native edit stops executing runtime, runtime fixture, and runtime unit-test Rustc actions; app still rebuilds                     |
| App composition boundary | About 115–130 s → 80–110 s                                                  | Native edit also stops executing app and app-test Rustc actions; native tests, façade, tools, and integration links/reruns remain |

Those ranges are deliberately modest: on 30407 runtime's production action was only 12.84 seconds and its fixture 19.15 seconds. They cannot justify claiming 25 minutes of measured compiler savings. For the 2,248-second outlier, **a numerical post-change prediction is not identifiable from the existing logs**. The project target is still <480 seconds, but the unexplained same-key replay/wait must be accounted for if it persists. The design does not manufacture a “37.5 → 7.9 minutes” forecast to conceal that gap.

For frequently edited shared contracts, the two cuts do not change the runtime/app compile path. This is an explicit limitation: WorkDb's 44/100 exposure will remain. The expected benefit per implementation effort is high for the named leaf case and low for broad shared-schema work; the latter is not disguised as success here.

### Acceptance and measurement order

Before editing in each implementation PR, record the current base SHA, toolchain/configuration, source change, and an ordinary CI baseline. A baseline must distinguish a new native action digest from a repeated identical digest. Capture Bazel profiles alongside existing compact execution logs when investigating the long pre-execution interval; reuse the existing per-invocation artifact allocation in `.buildkite/steps/ci-execlog.sh` if durable profiling plumbing is needed. Do not change caches, optimization, or scheduling to manufacture a baseline.

For each cut, then:

1. Run affected crate tests through `bazel test --remote_download_outputs=minimal`, the engine suite, and the normal repository check. Exercise real socket startup and credential injection through the existing façade fixtures, including fallback/error and disconnect behavior. Preserve test-name inventories if any tests move.
2. Inspect configured Rust actions (`bazel aquery`) and their inputs. Reject a surviving native dependency through a fixture, default constructor, source glob, or production alias. Retain stamped-provenance isolation as an independent guard.
3. Use ordinary PR CI with a behavior-preserving native-leaf comment edit. Record every attempt, action digest, cache/runner result, build/test critical path, and full job duration. No implementation is credited on the basis of a local microbenchmark or a wholly cached no-change rerun.
4. For final acceptance collect at least three qualifying CI leaf-edit observations per supported Linux/Darwin configuration. Each must be below 480 seconds and show no native-triggered compile of the five large actions. This is a finite acceptance sample, not a statistical guarantee of the fleet's future tail latency. Keep retries and failed/slow observations visible.

The first PR has a partial graph gate; it cannot certify the second PR's property. The final gate certifies only the delivered implementation and blocks declaring the project successful. If unrelated test execution, repeated equal-key execution, or pre-execution waiting still prevents 480 seconds, classify it from real CI evidence and amend this design with a bounded remedy. Do not broaden a credential-boundary PR into an unreviewed infrastructure repair or declare the latency goal met because compilation alone got faster.

### GitHub storage boundary — implementation record

Implemented against main `2bf98e9b3457`. Native keychain construction for GitHub OAuth now lives in the app composition root. `github_tracker`, runtime, `runtime_test_support`, and `engine_lib_test` compile against `tools/boss/credential-store` only. Storage coordinates, JSON token records, `gh` fallback, disconnect deletion, and error-message prefixes are unchanged. There is no process-global provider.

The persistent guard is `//tools/boss/engine/core:credential_compile_boundary_test`. It walks compile attributes of the declared genquery graph (`deps`, `proc_macro_deps`, `srcs`, `compile_data`, `crate`, `crate_root`, `actual`) and ignores `data`, so a runfiles-only `bossctl` edge cannot masquerade as a compile-input regression. App is the positive control: it must still reach `//tools/boss/keychain`.

Configured `aquery` of the Darwin `fastbuild` Rustc actions previously inspected on main `65e6bdc5f0dc` plus the GitHub storage-boundary change (structural evidence, not a CI cache measurement):

| Rustc action                             | `credential-store` rlib | `keychain` rlib | `keyring` crate |
| ---------------------------------------- | ----------------------- | --------------- | --------------- |
| `core:runtime`                           | present                 | absent          | absent          |
| `core:runtime_test_support`              | present                 | absent          | absent          |
| `core:engine_lib_test`                   | present                 | absent          | absent          |
| `github_tracker` / `github_tracker_test` | present                 | absent          | absent          |
| `app:app` / `app:app_test`               | present                 | present         | present         |

The action-input inspection supports the expected boundary: a native-only edit should still invalidate app while leaving runtime, its fixture, and its unit-test binary unaffected. It does not demonstrate cache outcomes or elapsed-time savings.

Implementation CI attempts (both change `github_tracker`, so both can recompile runtime):

| Build                                                   | Head           | bazel-build-test full job | Interpretation                                                  |
| ------------------------------------------------------- | -------------- | ------------------------- | --------------------------------------------------------------- |
| [35083](https://buildkite.com/flunge/mono/builds/35083) | `e997247c2445` | 18m01s                    | Implementation attempt; not a native-only experiment            |
| [35137](https://buildkite.com/flunge/mono/builds/35137) | `39300cad5bff` | 19m18s                    | Subsequent implementation attempt; not a native-only experiment |

The implementation merge base is `2bf98e9b3457fa1bdaad835eeae44f507caeeec6`. The aquery above predates that rebase. Following alias `actual` edges in the persistent guard exposes `reqwest → rustls-platform-verifier → security-framework` in both runtime and github_tracker. The guard forbids keychain/keyring credential storage but permits the `reqwest → rustls-platform-verifier → security-framework` TLS certificate-verification path, which is third-party, changes only on version bumps, and preserves existing macOS trust behaviour. The table does not establish the absence of all transitive platform frameworks.

### First-cut native-leaf CI experiment (partial)

Ordinary CI after [#4709](https://github.com/spinyfin/mono/pull/4709) merged, with unchanged cache, optimization, and scheduling. The stimulus is two crate-doc lines in `tools/boss/keychain/src/lib.rs` on [#4748](https://github.com/spinyfin/mono/pull/4748). Compact execution logs are the uploaded `bazel-execlogs/**/*.bin.zst` artifacts. Passed jobs cannot be retried; `bazel-any` ran the leaf-edit `bazel-build-test` on Linux, so Darwin leaf-edit Rustc outcomes come from the same builds' `mac-app-build` logs, which compile engine rust as a dependency. This record is a **partial** experiment: it delivers a same-configuration baseline/leaf-edit pair for `runtime` (and `github_tracker`) on Darwin `fastbuild`, and does not deliver that pair for `runtime_test_support` or `engine_lib_test`.

| Role      | Build                                                   | SHA                               | Host / OS                       | `bazel-build-test` wall |
| --------- | ------------------------------------------------------- | --------------------------------- | ------------------------------- | ----------------------: |
| Baseline  | [35277](https://buildkite.com/flunge/mono/builds/35277) | `3452cfb9417a` (main, no comment) | `arbitrary-2-any`, Darwin arm64 |                 533.5 s |
| Leaf-edit | [35284](https://buildkite.com/flunge/mono/builds/35284) | `d38658ba9539` (comment only)     | `empiricist-2`, Linux amd64     |                1130.4 s |

**`darwin_arm64-fastbuild`** (same configuration as Darwin `bazel-build-test`). Leaf-edit rows are from 35284 `mac-app-build`; baseline digests match 35277 `bazel-build-test` and `mac-app-build`.

| Rustc action     | Baseline digest / outcome                                                           | Leaf-edit digest / outcome                                                          |
| ---------------- | ----------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| `keychain`       | `a1de82c53327a66dd06848473fd08e45b7ee4cbb4054fe2a91d45ed27d1943eb` disk cache hit   | `d597ab324f6e8c63a585979f3e888822fea1d4d74fc0016d5bb0d00d8a653d8b` remote exec      |
| `runtime`        | `a81c1dba7d2ebca536c9fcdd28ca3f943cd98df8a14bcb18e8fc8add46f0993b` remote cache hit | `a81c1dba7d2ebca536c9fcdd28ca3f943cd98df8a14bcb18e8fc8add46f0993b` remote cache hit |
| `github_tracker` | `2ef998daccb84b73638ff0015020453890647ae16729a0417e1521fdd44a6542` disk cache hit   | `2ef998daccb84b73638ff0015020453890647ae16729a0417e1521fdd44a6542` remote cache hit |
| `app`            | `84228c7e2808d37d8393b1ad760baf737982c0ce6ff420f1dc85dd5a2b50e40b` remote cache hit | `17cf64d4b71167f3b8606aa08d031bc72ebfbe08cb1b95b357e1e677bc40d266` remote exec      |

A native keychain edit therefore invalidates keychain and app and leaves runtime and github_tracker on the same action key. App is the positive control.

A second Darwin configuration (`darwin_arm64-fastbuild-macos-arm64-min15.0-ST-…`) executed `runtime` digest `9c21abb2932ec3f0853766fe183a2065d7f53f563b28e3fb4d7c551c84000a2a` on both baseline and leaf-edit. That is same-key replay, not source invalidation. Keychain and app digests in that configuration did change.

**`k8-fastbuild` leaf-edit `bazel-build-test`** has no Linux parent-SHA baseline: 35277 ran on Darwin. In 35284, keychain executed, github_tracker was a remote cache hit, and runtime, `runtime_test_support`, `engine_lib_test`, app, and `app_test` executed. Linux runtime execution is not evidence that the comment changed runtime's digest. This was the first Linux `bazel-build-test` of SHA `3452cfb9417a`'s engine graph; the parent includes [#4687](https://github.com/spinyfin/mono/pull/4687), which edits `execution-contracts`, a runtime compile input. Darwin `fastbuild` shows the runtime digest did not change.

`runtime_test_support` (`46ef74353467621b65b2267b3bb8f0ad43f870b3e9f0b7101ea57909a7da5c40`) and `engine_lib_test` (`510c0ea3b341d33bb2cd8bc3678213c4244959438fbb6b582c2c3554629f5f1f`) were remote cache hits on Darwin `bazel-build-test` 35277. Those two test binaries do not appear in `mac-app-build` logs, so they have no Darwin leaf-edit spawn. Their only recorded leaf-edit execution is on Linux 35284, which has no Linux parent-SHA baseline and therefore no digests to compare. A same-configuration pair could not be collected from these ordinary-CI jobs: 35277's Darwin `bazel-build-test` is the only baseline that built both targets, 35284's Darwin `mac-app-build` does not build them, and 35284's Linux `bazel-build-test` has no matching Linux baseline. Those two targets remain unmeasured in this first-cut experiment. The remaining measurement is deferred from this PR and tracked as deferred scope on the native-leaf experiment follow-up. The compile-boundary guard still forbids keychain in their compile inputs; that is structural evidence, not the requested CI measurement.

**Critical paths and the 30407 forecast**

| Job                   | Build elapsed / critical path | Test elapsed / critical path | Whole `bazel-build-test` |
| --------------------- | ----------------------------: | ---------------------------: | -----------------------: |
| 35277 Darwin baseline |          129.326 s / 125.24 s |         390.200 s / 200.68 s |                  533.5 s |
| 35284 Linux leaf-edit |          615.264 s / 609.20 s |         479.200 s / 246.26 s |                 1130.4 s |

35277's compile phase was almost fully cached (25 remote executions, 332 remote cache hits). Tests still took 390 s. The approximately 139 s → 115–130 s forecast against [30407](https://buildkite.com/flunge/mono/builds/30407) is not the current job shape and is not met. That Darwin baseline already exceeds the 480 s full-job gate with cached compiles because test execution dominates. The Linux 609 s build critical path includes 313 remote executions, consistent with a cold Linux cache for this SHA; no Linux baseline exists to confirm. That path is not native-leaf invalidation of runtime.

This partial experiment measures the first-cut runtime boundary, where app remains the positive control. The app-composition record below measures the combined final boundary, including runtime_test_support and engine_lib_test; it does not retroactively establish the first-cut-only forecast.

### App composition boundary — implementation record

Native GitHub and Trunk construction now belongs to `core/bootstrap.rs`, explicitly outside runtime's `src/**/*.rs` glob. The facade preserves `boss_engine::app::{run, serve, serve_with_merge_probe, serve_with_overrides}`; these entry points share one native credential factory and delegate to app with an explicit storage bundle. Existing socket integration fixtures continue to use those facade entry points. App unit tests supply independent in-memory stores instead of constructing native backends.

Trunk now applies its existing token policy over `CredentialStore`. Its storage coordinates, error prefix/source chain, environment precedence, and synchronous read behavior are unchanged. Set/status and API reads share the same injected storage. In particular, status still surfaces a storage read failure even when the environment supplies an override, while API-token resolution still returns a nonempty override before attempting storage. GitHub restore, sync resolution, and disconnect share the injected GitHub store as before.

The persistent compile guard now checks every runtime, GitHub, Trunk, and app production/test root separately. Each must reach the storage contract and must exclude native credential dependencies and the bootstrap source. The facade is the positive control: it must include keychain and bootstrap. Native dependencies hidden behind aliases, fixture/test dependencies, source attributes, and compile-data attributes are rejected; runfiles-only edges remain permitted. Keychain visibility is restricted to core.

Local validation on the implementation based on `3452cfb9417a59363dd778787be2f4053a16dfc7`:

- `bazel test //tools/boss/trunk_auth:trunk_auth_test //tools/boss/engine/core:credential_compile_boundary_test`: both targets passed (115.227 s elapsed, 109.10 s Bazel critical path; reported test execution 0.3 s and 1.0 s).
- `bazel test //tools/boss/engine/app:app_test --test_filter=app::tests::credentials`: passed across the existing eight shards (497.202 s elapsed, 496.69 s critical path, maximum shard execution 5.2 s). It exercises GitHub restore/sync/disconnect, Trunk set/status/API reads across replacement, and unavailable-storage behavior. An earlier attempt exited 34 because source formatting overlapped upload preparation and changed three input sizes; the stable-input rerun passed. This was a local invocation race, not a test flake.
- `bazel run @rules_rust//tools/upstream_wrapper:cargo -- update --workspace` and `bazel mod deps --lockfile_mode=update`: succeeded; only first-party dependency entries changed in `Cargo.lock`, and `MODULE.bazel.lock` remained unchanged.
- `bin/checkleft run`: 26 checks passed on the 21 changed files, including the native leaf edits and evidence update.

After a clean rebase onto `6fa927755b244f46d55e69fd887bba674f738cbe`, configured Darwin `bazel aquery 'mnemonic("Rustc", set(//tools/boss/engine/core:runtime //tools/boss/engine/core:runtime_test_support //tools/boss/engine/core:engine_lib_test //tools/boss/engine/app:app //tools/boss/engine/app:app_test //tools/boss/engine/core:engine_lib))' --output=jsonproto` confirmed:

| Rustc action                                | Contract rlib | Native keychain/keyring inputs | Bootstrap source |
| ------------------------------------------- | ------------- | ------------------------------ | ---------------- |
| Runtime, runtime fixture, runtime unit test | Present       | Absent                         | Absent           |
| App, app unit test                          | Present       | Absent                         | Absent           |
| Facade                                      | Present       | Present                        | Present          |

The query included the `fastbuild` actions and the `opt-exec` variants of runtime, runtime fixture, app, and facade; all satisfied the same boundary. This is configured input evidence, not an elapsed-time measurement.

The ordinary main baseline [35277](https://buildkite.com/flunge/mono/builds/35277), at the original base SHA, completed `bazel-build-test` in **533.523 s**, from 04:37:11.474 to 04:46:04.997 UTC on 2026-12-12. Build elapsed/critical path were 129.326/125.24 s; test elapsed/critical path were 390.200/200.68 s. The five large Rustc actions were remote-cache hits. This is context for the full-job acceptance target, not a controlled leaf-edit comparison. The same-SHA merge-queue build [35265](https://buildkite.com/flunge/mono/builds/35265) took 482.287 s but skipped test execution, so it is excluded from full-CI acceptance.

### Ordinary CI leaf-edit measurements (2026-12-12)

**The compile boundary passes; the <480-second full-job acceptance requirement does not.** Three distinct native-only observations per platform are Darwin builds 35309, 35310, and 35344, and Linux builds 35312, 35320, and 35319. Darwin took 161.884, 134.066, and 67.501 seconds. Linux took 636.287, 421.585, and 578.232 seconds. Keep the two slow Linux results in the acceptance sample: a green test suite is not a green latency result.

The first series uses default-branch base `6fa927755b244f46d55e69fd887bba674f738cbe`, implementation baseline `fbe12662313dee2bd0e8d6deb166eb54bc47322c`, and native-only descendants `aaf6b66dc2177a74be92b15b2452926259fbda2a`, `a75b7561f5ef0716b7a6131a7293ddb76f3c6b9b`, and `091c893616c4a19766ad1848d07acf1128e24f8d`. Each successive edit changes only comments in `tools/boss/keychain/src/lib.rs`. The initial Darwin build 35300 compiled app/app_test concurrently with the implementation baseline at identical action digests, so it is retained but excluded from the warm leaf-edit sample.

After incorporating upstream coordinator changes, the second series uses base `df991e2426aace5b60cf5a50fc9c19aeb7cae4e7`, baseline `6293c00cd10a708a102a9378502d1353b0dc7886`, and native-only descendant `f5f20f724571b34e3b6b9d52019223bf564115a8`. The last edit corrects the entitlement-detection comment: signing alone does not grant keychain access. Baseline jobs completed on both configurations before that edit was published. This pair is compared within its own base; upstream-induced changes to runtime/app keys are not credited to credential isolation.

All runs use the normal `bazel-any` queue, CI configuration, Clippy aspect, optimization, cache settings, target set, and sandboxed tests. Queue placement selected the platform; additional attempts needed for coverage are all listed below. Several jobs overlapped on the shared pool. These are real fleet observations, not an isolated causal estimate of wall-time savings. Full duration is `finished_at - started_at`, including setup, all build/test phases, retries, and artifacts; the wait before Buildkite starts the job is excluded. Main build and test phase durations are reported separately and do not sum to the full job because helper builds and setup also take time.

| Build                                                   | Configuration | SHA            | Main build elapsed / critical (s) | Test elapsed / critical (s) | Full job (s) | Retried tests |
| ------------------------------------------------------- | ------------- | -------------- | --------------------------------- | --------------------------- | ------------ | ------------- |
| [35300](https://buildkite.com/flunge/mono/builds/35300) | Darwin arm64  | `091c893616c4` | 257.338 / 249.59                  | 223.232 / 135.09            | 509.014      | 0             |
| [35302](https://buildkite.com/flunge/mono/builds/35302) | Darwin arm64  | `fbe12662313d` | 225.626 / 220.62                  | 223.901 / 136.82            | 473.824      | 0             |
| [35303](https://buildkite.com/flunge/mono/builds/35303) | Linux amd64   | `fbe12662313d` | 497.904 / 490.55                  | 331.834 / 187.00            | 928.490      | 0             |
| [35309](https://buildkite.com/flunge/mono/builds/35309) | Darwin arm64  | `aaf6b66dc217` | 123.992 / 121.91                  | 20.374 / 17.29              | 161.884      | 0             |
| [35310](https://buildkite.com/flunge/mono/builds/35310) | Darwin arm64  | `a75b7561f5ef` | 105.548 / 101.59                  | 10.984 / 8.39               | 134.066      | 0             |
| [35312](https://buildkite.com/flunge/mono/builds/35312) | Linux amd64   | `aaf6b66dc217` | 279.417 / 270.45                  | 249.755 / 244.46            | 636.287      | 2             |
| [35313](https://buildkite.com/flunge/mono/builds/35313) | Darwin arm64  | `a75b7561f5ef` | 59.840 / 54.27                    | 34.648 / 31.21              | 112.540      | 0             |
| [35314](https://buildkite.com/flunge/mono/builds/35314) | Darwin arm64  | `091c893616c4` | 39.654 / 37.00                    | 33.602 / 31.13              | 81.800       | 0             |
| [35315](https://buildkite.com/flunge/mono/builds/35315) | Darwin arm64  | `a75b7561f5ef` | 21.603 / 3.99                     | 59.586 / 45.52              | 95.965       | 0             |
| [35316](https://buildkite.com/flunge/mono/builds/35316) | Darwin arm64  | `091c893616c4` | 20.065 / 5.01                     | 58.692 / 44.50              | 94.347       | 0             |
| [35318](https://buildkite.com/flunge/mono/builds/35318) | Darwin arm64  | `a75b7561f5ef` | 5.322 / 0.36                      | 2.065 / 0.22                | 14.970       | 0             |
| [35319](https://buildkite.com/flunge/mono/builds/35319) | Linux amd64   | `091c893616c4` | 349.361 / 318.19                  | 146.369 / 125.98            | 578.232      | 0             |
| [35320](https://buildkite.com/flunge/mono/builds/35320) | Linux amd64   | `a75b7561f5ef` | 264.237 / 257.35                  | 87.033 / 84.42              | 421.585      | 0             |
| [35325](https://buildkite.com/flunge/mono/builds/35325) | Darwin arm64  | `6293c00cd10a` | 242.748 / 239.70                  | 213.463 / 210.56            | 473.289      | 0             |
| [35327](https://buildkite.com/flunge/mono/builds/35327) | Darwin arm64  | `6293c00cd10a` | 197.300 / 171.36                  | 212.750 / 191.80            | 445.909      | 0             |
| [35328](https://buildkite.com/flunge/mono/builds/35328) | Linux amd64   | `6293c00cd10a` | 424.234 / 415.80                  | 131.496 / 94.85             | 628.271      | 0             |
| [35338](https://buildkite.com/flunge/mono/builds/35338) | Linux amd64   | `f5f20f724571` | 140.363 / 135.20                  | 172.681 / 144.84            | 367.602      | 0             |
| [35339](https://buildkite.com/flunge/mono/builds/35339) | Linux amd64   | `f5f20f724571` | 116.196 / 111.33                  | 174.291 / 152.97            | 346.629      | 0             |
| [35340](https://buildkite.com/flunge/mono/builds/35340) | Linux amd64   | `f5f20f724571` | 74.998 / 71.33                    | 157.662 / 143.32            | 287.418      | 0             |
| [35344](https://buildkite.com/flunge/mono/builds/35344) | Darwin arm64  | `f5f20f724571` | 41.700 / 35.75                    | 9.856 / 7.39                | 67.501       | 0             |

Builds 35313, 35314, 35315, 35316, and 35318 repeat already-observed Darwin native digests. They are cache observations, not additional qualifying edits; in particular the 14.970-second replay cannot be used as the improvement. Any repeated final-leaf digest is treated the same way. All listed jobs passed. No test retry is hidden by replacing a run with its fastest attempt.

#### Configured action evidence

Compact execution-log artifacts are under each linked job's `bazel-execlogs/<job-id>/02-build.bin.zst` (and the other numbered build/test logs); retry evidence is in `flaky-tests.json` and its referenced logs. Decoding `ExecLogEntry.Spawn` provides target, action digest, runner/cache result, metrics, and transitive input-set paths. Both configurations show the contract rlib in the five large actions and exclude keychain/keyring/bootstrap inputs; the facade includes those native inputs as the positive control. This confirms the Linux configured inputs in real CI in addition to the local Darwin aquery.

The large-action digests below remain equal to the corresponding baseline whenever emitted in a leaf run. On Darwin 35309/35310 and Linux 35320, Bazel incrementality emits no spawn for the already-up-to-date large actions. Linux 35312 records all five cache hits, while 35319 records app/app_test hits and reuses the runtime actions incrementally. Darwin cache observations 35313/35314 also record all five matching keys. Absence of a spawn is reported as incremental reuse, not as an invented remote-cache hit. Cached metrics can contain historical timestamps; only non-cached spawn execution is counted as work in that invocation.

| Baseline build | Large Rustc action     | Action digest                                                      |
| -------------- | ---------------------- | ------------------------------------------------------------------ |
| 35302          | `runtime`              | `035e741e7d35a3d74790aa260a3ffaf2681b7fb565b2d12c4add89534abb8ebb` |
| 35302          | `engine_lib_test`      | `6d47ebedee88aaa06a809a25cf7cde26f249218d8413aaee886f490a85095c42` |
| 35302          | `runtime_test_support` | `521557a7e4e221b2a39a22aa290ba2e6fce58ad152c7b25376afbc16586f9999` |
| 35302          | `app`                  | `c59ef893a88ab30ec21eb7cd5beffc3ef5d52fb0913de7b5cfb253a8127115fe` |
| 35302          | `app_test`             | `713d5eb85ac8ce710722e8f45041d1659fbc0595fc6822939a5f18f2660a5c85` |
| 35303          | `runtime_test_support` | `2865c5266b8b413fce97384638a3399237f60cb7d36f4e54b196d7f4debed85c` |
| 35303          | `engine_lib_test`      | `fcc25acd8a1648a023f7017aee707994ee9842b67fee8494ddaf76afee58a4af` |
| 35303          | `runtime`              | `fa73b95b33958de022654f4281a745a3f1d42379b4e720c3499213575314e192` |
| 35303          | `app`                  | `9f5279f583af88735de9619d9064ee0358127407f98407bb5a24e64149b76e43` |
| 35303          | `app_test`             | `7e3aa0aae62c8ad1732bf4480490eaafabc8adad5a7ab4471a7fe7a2920abfd5` |
| 35325          | `runtime`              | `b5721187ce8bed8c429ace709cae4ca52ed9abfb2d1380bff3a5af03724f1e28` |
| 35325          | `runtime_test_support` | `8c281c9a07c50a0dce0b662fc694ec0528bae476314d333d2456572b5d03bb62` |
| 35325          | `engine_lib_test`      | `a527e2b9f75513b05ca2ffb10386673a7f75361ab354aac4c3baffd07096356f` |
| 35325          | `app_test`             | `863c0c54dd7d2f6260653bc304113cd62f387ac70a5e7160fec4246020968a54` |
| 35325          | `app`                  | `0aa19899d36ce8825b534bba58e1870ccd2386723afd776bb4e3083b7f910a30` |
| 35328          | `runtime_test_support` | `6fbd6c7c1c38d057db8f55cb0e5afb905c0dc0a63f492a92619ba81f8987fe81` |
| 35328          | `runtime`              | `4f360075bf3ca35858308495b776ff39a6f156e08a6608f194c156abc4d61620` |
| 35328          | `engine_lib_test`      | `db1c1a73f5b9ea5e6ea88ad6e087a86577318010c43155e46ca46da29ed946d0` |
| 35328          | `app`                  | `63848c4a29d7c6bc087d5ec20fa8918ca2fb743f50a1af7c1226213a74685db4` |
| 35328          | `app_test`             | `63bb2e6797ba614f513289ef2c70e32259bebf7254ff9947988ef4999efb42f8` |

Darwin 35344 has a new native production digest and matching protected keys, but the native production crate and facade are shared-cache hits. Its native unit-test Rustc action actually executes under new digest `0cd86dc0999845ede4139585ba0e1f3e39e951cc6db5b29ed9b0ea5734d52078` (2.033 seconds total, 0.019 queued, 0.741 executing). It is a source-changing leaf observation, not a wholly cached no-change replay; its 67.501-second duration must still be read with those cache outcomes, not attributed entirely to the dependency cut.

Native and facade action keys change with the source variants, while the protected large keys do not. The positive-control keys and runners are:

| Build | Native keychain Rustc digest                                       | Facade Rustc digest                                                | Native / facade runner              |
| ----- | ------------------------------------------------------------------ | ------------------------------------------------------------------ | ----------------------------------- |
| 35300 | `7818aef89c5504570097cd81da480fe203e04cc89485adcfc3330e9967dc4edb` | `d8347effbc0ce199ab5539824b5f88d6db79df255ee0e2a23738efdd34853319` | remote / remote                     |
| 35302 | `a1de82c53327a66dd06848473fd08e45b7ee4cbb4054fe2a91d45ed27d1943eb` | `0a3621f7fb4c8e3acde41bd014ddce173188d989ca90efb0f65f4f58c0f83104` | disk cache hit / remote             |
| 35303 | `e5e7d9da049678daaffd9f6ea8889d3fbefdeb5d075dfae578a53fe348ea4d7d` | `25ebfa03c6345c3f8007997815c66c5ed1faeacbe0cf4dd5d1eb32f01ab182c7` | disk cache hit / remote             |
| 35309 | `a88b11936b32b250cb1c3484087a1cd298a7161442adb737423f9565e5e85588` | `b8ea0b811741f3b5ff7955700f14afb4aa4a287275c891ad6d8bec145dbf4d8b` | remote / remote                     |
| 35310 | `8b7d5214456f2e64162e5f50e969bc37b1bd003e12d93f76fd5822cb64179347` | `f817e02751fd5f3373d62db7a005b7b603c07488fe43db6b148c941cf5fd1559` | remote / remote                     |
| 35312 | `d5f4853f1e18704fbf5afbcbacae06805b8927463e457e2984ea0fd0562c236c` | `de7167d5ce4cb5c5ed67dfd61d2647b30033b22e8c1ff860bcec5d0036f155bf` | remote / remote                     |
| 35313 | `8b7d5214456f2e64162e5f50e969bc37b1bd003e12d93f76fd5822cb64179347` | `f817e02751fd5f3373d62db7a005b7b603c07488fe43db6b148c941cf5fd1559` | remote cache hit / remote cache hit |
| 35314 | `7818aef89c5504570097cd81da480fe203e04cc89485adcfc3330e9967dc4edb` | `d8347effbc0ce199ab5539824b5f88d6db79df255ee0e2a23738efdd34853319` | remote cache hit / remote cache hit |
| 35315 | `8b7d5214456f2e64162e5f50e969bc37b1bd003e12d93f76fd5822cb64179347` | `f817e02751fd5f3373d62db7a005b7b603c07488fe43db6b148c941cf5fd1559` | remote cache hit / remote cache hit |
| 35316 | `7818aef89c5504570097cd81da480fe203e04cc89485adcfc3330e9967dc4edb` | `d8347effbc0ce199ab5539824b5f88d6db79df255ee0e2a23738efdd34853319` | disk cache hit / disk cache hit     |
| 35318 | incremental, no spawn                                              | incremental, no spawn                                              | no execution / no execution         |
| 35319 | `9b96b316c57259184a7adecf15b0ee9681bd17f60e02462ac2148bc02ed9793d` | `ae6a13814bfc766891148b099ead59e1406d3754c39b288283f717733dcdcdab` | remote / remote                     |
| 35320 | `4428d0b1d78feaf5e81cec86a124aefa845c903b10bbd8611a9e2fa3a4a0e0f0` | `18ae5d20c7312aefe8caa70354a30e56ed5f850ad05b49364555c15630bf5a53` | remote / remote                     |
| 35325 | `7818aef89c5504570097cd81da480fe203e04cc89485adcfc3330e9967dc4edb` | `2a7b27c052230599bdfc166c2735be2a482de34618eb45ff56962be3d6709caa` | disk cache hit / remote             |
| 35327 | `7818aef89c5504570097cd81da480fe203e04cc89485adcfc3330e9967dc4edb` | `2a7b27c052230599bdfc166c2735be2a482de34618eb45ff56962be3d6709caa` | disk cache hit / disk cache hit     |
| 35328 | `9b96b316c57259184a7adecf15b0ee9681bd17f60e02462ac2148bc02ed9793d` | `627f562295de4b872f8ddda393a86f69df803a75d89124606aec772216888c26` | disk cache hit / remote             |
| 35338 | `29fe08f6de959b9961b1883f351ef6a2428b4699caf52cabfe356e02a115cf73` | `647e42ee9bc440e712f145ed5d4382312f4aed6fec2e3c97671579bda3a9b7a2` | remote / remote                     |
| 35339 | `29fe08f6de959b9961b1883f351ef6a2428b4699caf52cabfe356e02a115cf73` | `647e42ee9bc440e712f145ed5d4382312f4aed6fec2e3c97671579bda3a9b7a2` | remote cache hit / remote           |
| 35340 | `29fe08f6de959b9961b1883f351ef6a2428b4699caf52cabfe356e02a115cf73` | `647e42ee9bc440e712f145ed5d4382312f4aed6fec2e3c97671579bda3a9b7a2` | remote cache hit / remote cache hit |
| 35344 | `303c1ab8b25d2f7247e72f0e33c58119a4f9651b6e17c080fb8fcd2291425d13` | `dd1330c5639da7478f00a3468748ae7814651610f895c12fcdbe639c4bee2e93` | disk cache hit / disk cache hit     |

#### Slow-run classification and revised next cut

Linux 35312 spent 66.623 seconds queued and 0.071 seconds executing the native production Rustc action; the facade spent 57.995 seconds queued and 0.449 seconds executing. Its test phase took 249.755 seconds with a 244.46-second critical path. Two coordinator targets failed on attempt one and passed unchanged on attempt two. `bg_coordinator_e2e_test::flag_on_parks_pending_gatekeeper_then_timeout_sweep_fails_open` observed `Open` where it expected `PendingGatekeeper`, after enabling a one-second evaluation deadline and a 100-ms sweep. `ci_bg_coordinator_judgement_e2e_test::unavailable_and_timeout_fall_back_to_deterministic_behaviour_never_pass` timed out waiting for the mock prompt. Their failed attempts queued for 78.388 and 83.876 seconds, respectively; the passing attempts queued for 24.638 and 29.004 seconds. The failure logs and second-attempt results are preserved in build 35312 artifacts.

These are classified as unrelated timing-sensitive coordinator-test failures: the native-only source change does not alter coordinator state transitions, the same implementation baseline passed, and both reruns passed without a code change. The mock-prompt race is the one addressed by upstream [PR #4715](https://github.com/spinyfin/mono/pull/4715), included by the clean rebase. The initial-state assertion remains a separate fixture-ordering issue; do not dismiss it merely because a retry passed or raise its deadline to hide it. The rebased Linux baseline passed with no recorded retries.

Linux 35319 exceeded 480 seconds without test retries. Its main build took 349.361 seconds and tests 146.369 seconds. The five large actions did not recompile, but native-dependent CLI integration actions still did: `task_show_runs_test` queued 91.539 seconds and executed 24.657 seconds; `task_list_search_test` queued 95.483 seconds and executed 39.248 seconds. The source cut therefore removes the giant runtime/app compile chain but does not remove the facade's downstream test-link fan-out or remote queue delay.

The 115–130 → 80–110-second reference projection is not validated by these observations and does not explain build 30812. The revised design keeps <480 seconds unchanged and requires a bounded next experiment: capture client profiles with the existing per-invocation artifact allocation and correlate ready/queued/executing intervals for one Linux native edit; separately make the coordinator fixture hold its timeout sweep until the initial pending state has been observed, then release it to test the real timeout transition. For the remaining Rust fan-out, prototype one CLI socket test using the engine executable as a runfiles dependency instead of a facade compile dependency, preserving fixture isolation and the real socket path. Compare its action key and full-job timing before extending that split. Repeat the three-edit sample on both configurations before claiming project acceptance. Do not change caching, skip tests, weaken assertions, or infer that another source-file split alone fixes remote waiting.

GitHub's check watcher briefly exited with a GraphQL rate-limit error; Buildkite watches continued, and the GitHub watcher subsequently recovered. This was a monitoring interruption, not a CI failure.

## Risks / open questions

- **Unattributed delay is material.** Compact logs do not explain the long interval before the recorded spawns in 30812 or why identical completed action keys executed again. Request/profile/scheduler evidence is needed for a causal explanation. The same-key observation rules out describing this pair as changed-source invalidation, but does not identify a cache bug.
- **The eight-minute requirement is not proven by the forecast.** Darwin baseline 35277 completed in 533.5 s with cached compiles and 390 s of tests; the partial first-cut experiment measured runtime on Darwin but not runtime_test_support or engine_lib_test. The combined boundary below has measurements for all five large actions and passes its structural checks, but two qualifying Linux samples still exceed the full-job requirement.
- **Study coverage is bounded.** The 100-PR counts are observed branch-build associations plus a current graph, not 100 controlled counterfactuals or an exhaustive history of every earlier branch attempt. Do not label the table's co-occurrences as exclusive causal attribution.
- **Moving error types can change behavior.** Check formatting/source chaining and fallback decisions; preserve token confidentiality and storage coordinates. Internal constructor signatures change explicitly, while external socket/protocol behavior stays stable.
- **Test data dependencies still matter.** Small tools and fixture entry points can rebuild/relink, and test execution may dominate after the compile cut. A lower Rustc count alone is not acceptance.
- **Growth can consume the savings.** Recheck source membership and boundaries against latest main before each PR. Source-file counts and historical timings are dated evidence, not limits to encode in tests.

No human decision is needed to choose the existing composition boundary over a global registry. The unresolved CI cause is an evidence question, not a request to approve cache bypasses or relax the elapsed-time target.

## Proposed implementation task breakdown

Breakdown size: 2 entries (2 in-scope, 0 deferred) — GitHub storage is the sole native credential path into runtime, and Trunk plus app startup form the second boundary that must move above app.

The entries are ordered and must not run in parallel: both substantially edit app construction, keychain visibility, and Cargo/Bazel dependency plumbing. The second must forward-port and preserve the first's contract and tests. No broad test or handler migration is scheduled. Root `CHECKS.yaml` limits PRs to 30 non-deleted files; these estimates include the new crate's six files including its source, consumer plumbing, tests, locks, and the evidence refresh, and stay below the 25-file planning bound without a bypass.

### Remove native credential storage from runtime's GitHub dependency

Introduce the minimal storage contract crate and use it immediately in GitHub credential resolution/OAuth persistence, with native construction temporarily owned by app. Preserve the existing backend implementation and credential semantics. This cuts the only native-keychain compile path into runtime and its fixture/unit-test variants, while app remains a native consumer. Include a baseline/action-input comparison and real CI measurement in the PR evidence; expected whole-job reference time is approximately 139 seconds before and 115–130 seconds after, subject to the waiting caveat above.

**Major deliverables:**

1. An exercised lower-level get/set/delete contract and error surface, implemented by the existing native store and consumed by GitHub OAuth/resolution without a native dependency.
2. Updated production app construction plus existing credential fallback, persistence, deletion, and fake-store tests; no new process-global provider or changed storage format.
3. A compile-input boundary guard and CI evidence that a native-only edit leaves runtime, runtime fixture, and runtime unit-test compilation cached/unaffected; report actual full-job timing against the forecast.

**Likely changed files:**

- `tools/boss/credential-store/BUILD.bazel` (new)
- `tools/boss/credential-store/Cargo.toml` (new)
- `tools/boss/credential-store/src/lib.rs` (new; contract and focused tests)
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/keychain/BUILD.bazel`
- `tools/boss/keychain/Cargo.toml`
- `tools/boss/keychain/src/lib.rs`
- `tools/boss/github_tracker/BUILD.bazel`
- `tools/boss/github_tracker/Cargo.toml`
- `tools/boss/github_tracker/src/github_oauth.rs`
- `tools/boss/github_tracker/src/credentials.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/tests/credential_compile_boundary_test.py` (new)
- `tools/boss/docs/designs/shorten-the-boss-engine-s-rust-build-critical-path.md` (refresh evidence)

Estimated size: ~19 files / ~1,100 changed lines

Effort: medium

Dependencies: none.

Scope: in-scope

### Construct native credentials above app and verify the leaf-edit target

Adapt Trunk storage to the existing contract and move both native credential factories into thin engine façade wrappers, outside runtime's source glob. Pass the credential bundle into app's production/fixture startup while preserving the existing façade entry points and the real socket integration path. Remove native dependencies from app's production and unit-test Rust actions. Expected reference job time is 115–130 seconds before and 80–110 seconds after; verify the separate <480-second full-CI acceptance requirement on both configurations rather than claiming the reference projection explains build 30812.

**Major deliverables:**

1. Trunk policy over injected storage and a façade-owned native composition path shared by production entry points and existing integration callers, with no native constructor left inside app.
2. Equivalent GitHub/Trunk startup, set/status/API-read, fallback, disconnect, and failure behavior through the existing tests and real fixture entry points; preserve narrow visibility and fixture isolation.
3. Extended action-input guards and three qualifying leaf-edit CI observations per platform, including full timing and any retry/slow-run evidence; revise the design if the elapsed-time goal still fails.

**Likely changed files:**

- `tools/boss/trunk_auth/BUILD.bazel`
- `tools/boss/trunk_auth/Cargo.toml`
- `tools/boss/trunk_auth/src/lib.rs`
- `tools/boss/keychain/BUILD.bazel`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/trunk_auth.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/github_auth_tests.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/core/src/facade.rs`
- `tools/boss/engine/core/bootstrap.rs` (new, explicitly outside runtime's glob)
- `tools/boss/engine/core/tests/credential_compile_boundary_test.py`
- `tools/boss/engine/core/tests/common/mod.rs`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/boss/docs/designs/shorten-the-boss-engine-s-rust-build-critical-path.md` (refresh evidence)

Estimated size: ~20 files / ~1,200 changed lines

Effort: medium

Dependencies: Remove native credential storage from runtime's GitHub dependency.

Scope: in-scope
