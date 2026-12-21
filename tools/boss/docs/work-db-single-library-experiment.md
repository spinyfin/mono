# Work-db single-library experiment

## Decision

The alias approach removes duplicate whole-library compilation and gives both fixture APIs the production `WorkDb` type, but the current patch is not ready to merge: ordinary tests still calling `WorkDb::open` lose cached fixture initialization. A repeated test-runtime comparison below measured a substantial regression. First migrate those callers to an explicitly named cached helper in a behavior-preserving prerequisite PR, then integrate the single-library implementation in a second PR and repeat the measurements. Retain the small `work-db-test-support` crate as the test-only fixture facade for its existing consumers; its implementation and callers remain intact. Private storage helpers stay inside work-db, without exposing production modules wholesale.

The timings below show lower compiler execution time and lower wall time in this sample. The magnitude of a repeatable build-time improvement remains unproven: action execution and queue times varied across the shared remote pool, and the measurements were sequential baseline/head batches, not randomized. Removing one Rustc and one RustcMetadata action is confirmed in every pair; eliminating those two actions alone does not explain the much larger observed whole-build difference.

## Method

Baseline: main at `3c94a4b25a5a560d748627e0ff7d5333f54a70e3`, including the small support crate from [PR #5315](https://github.com/spinyfin/mono/pull/5315). Both measured trees used this exact parent. The changed tree contains the single-library implementation in this PR. Measurements ran on the same Darwin arm64 host, Bazel 9.3.3, using the same configured remote-execution pool and agent configuration (CI stripping and pipelined compilation).

The publication rebase includes independent upstream engine changes after that pinned baseline, including crate extractions in PRs #5251 and #5254. The figures describe the controlled comparison on the common baseline, not a comparison of different upstream revisions. Two newly extracted consumers also had their work-db feature opt-ins removed during integration.

Resolve the test targets once and use that identical list on both sides:

```sh
bazel query 'tests(//tools/boss/engine/...) intersect rdeps(//tools/boss/engine/..., //tools/boss/engine/work-db:all)' --output=label
bazel build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks --profile=<sample>.profile.gz --execution_log_json_file=<sample>.execution.json -- <the 68 labels>
```

Each tree first received an unmeasured warm-up build. For repeats 1, 2 and 3, rename the local `stmt` variable in `query_ensure.rs::row_exists` to `probe_statement`, `existence_statement` and `prepared_probe`, respectively, updating both references. These are equivalent non-comment source edits, identical between each baseline/head pair. Restore the source after each build. No cache flags, action environment or toolchain settings changed; all caches stayed enabled. Every measured Rustc, RustcMetadata and Clippy action was a cache miss, with distinct work-db action digests for every sample.

The execution-log metric `executionWallTime` supplies execution seconds, and `queueTime` supplies queue seconds. Values are sums across parallel actions, not CPU seconds or elapsed build time. Do not subtract summed queue time from wall time. Critical path comes from the Bazel profile/build summary; wall time is monotonic process elapsed time including Bazel startup. All six commands exited 0. Warm-ups are excluded.

## Whole-build measurements

All durations are seconds. R = Rustc, M = RustcMetadata, C = Clippy. Counts include every executed action of that mnemonic across the selected targets' dependency graph.

| Tree/run   | Executed R/M/C | R execution | M execution | C execution | R queue | M queue | C queue | Critical path |    Wall |
| ---------- | -------------: | ----------: | ----------: | ----------: | ------: | ------: | ------: | ------------: | ------: |
| baseline/1 |      108/49/52 |     836.630 |     312.677 |     236.896 | 748.015 | 489.308 | 235.414 |       340.850 | 342.058 |
| baseline/2 |      108/49/52 |     953.778 |     259.467 |     288.681 |   4.054 |   0.554 |  39.341 |       260.450 | 261.940 |
| baseline/3 |      108/49/52 |    1035.367 |     369.268 |     324.667 |   2.124 |   0.307 |  17.503 |       341.320 | 342.595 |
| head/1     |      107/48/52 |     563.022 |     166.683 |     166.076 |   0.961 |   0.420 |   0.535 |       152.560 | 153.933 |
| head/2     |      107/48/52 |     577.872 |     157.923 |     145.478 |   1.103 |   0.392 |   0.448 |       194.240 | 195.239 |
| head/3     |      107/48/52 |     554.931 |     177.560 |     174.911 |   1.006 |   0.421 |   0.401 |       198.100 | 199.073 |

Medians (median of each run's total, not a sum of column medians):

| Quantity                                      |  Baseline |     Head |              Change |
| --------------------------------------------- | --------: | -------: | ------------------: |
| Rustc + metadata + Clippy execution           | 1501.926s | 895.781s | -606.145s (-40.36%) |
| Work-db libraries: Rustc + metadata execution |   95.394s |  28.426s |  -66.968s (-70.20%) |
| Critical path                                 |  340.850s | 194.240s | -146.610s (-43.01%) |
| Wall                                          |  342.058s | 195.239s | -146.819s (-42.92%) |

The graph has 209 executed Rustc/metadata/Clippy actions per baseline run and 207 per head run: two fewer (0.96%). Rustc is 108 → 107, metadata is 49 → 48, and Clippy is unchanged at 52. This aspect invocation produced no library Clippy action for either work-db library; the work-db unit-test and storage-behavior Clippy actions are included below.

## Work-db actions separately

Every cell is execution seconds / queue seconds. A dash means no action exists, not a cache hit. Target names are relative to `//tools/boss/engine/work-db:`. All listed actions executed exactly once in each applicable sample.

| Action                                   |     Baseline 1 |     Baseline 2 |      Baseline 3 |         Head 1 |         Head 2 |         Head 3 |
| ---------------------------------------- | -------------: | -------------: | --------------: | -------------: | -------------: | -------------: |
| `work-db` RustcMetadata                  | 22.446 / 3.258 | 12.967 / 0.011 |  15.595 / 0.010 | 11.560 / 0.006 | 11.563 / 0.003 | 14.586 / 0.004 |
| `work_db_test_support` RustcMetadata     | 22.888 / 3.483 | 30.376 / 0.009 |  18.868 / 0.010 |              — |              — |              — |
| `storage_behavior_fixture` RustcMetadata | 1.006 / 15.719 |  1.156 / 0.005 |   0.980 / 0.005 |  1.427 / 0.013 |  0.976 / 0.009 |  0.783 / 0.011 |
| `work-db` Rustc                          | 24.411 / 3.448 | 14.382 / 0.006 |  47.331 / 0.011 | 13.563 / 0.003 | 16.863 / 0.008 | 17.550 / 0.012 |
| `work_db_test_support` Rustc             | 25.649 / 3.485 | 22.284 / 0.014 |  14.091 / 0.009 |              — |              — |              — |
| `storage_behavior_fixture` Rustc         | 1.475 / 16.049 |  4.082 / 0.011 |   1.432 / 0.001 |  2.384 / 0.025 |  2.648 / 0.011 |  0.810 / 0.006 |
| `storage_behavior_test` Rustc            | 1.708 / 10.247 |  2.831 / 0.006 |   5.799 / 0.016 |  3.450 / 0.012 |  3.409 / 0.023 |  2.121 / 0.031 |
| `storage_behavior_test` Clippy           | 0.827 / 11.186 |  1.006 / 0.007 |   1.666 / 0.013 |  1.414 / 0.007 |  0.867 / 0.008 |  1.834 / 0.017 |
| `work_db_test` Rustc                     | 39.959 / 2.873 | 85.785 / 0.011 | 118.325 / 0.007 | 39.008 / 0.010 | 42.236 / 0.009 | 33.875 / 0.004 |
| `work_db_test` Clippy                    | 36.663 / 3.074 | 25.571 / 0.010 |  23.585 / 0.009 | 26.918 / 0.005 | 17.653 / 0.009 | 32.518 / 0.006 |

Critical-path chains from the profiles (runfiles tails omitted):

- Baseline 1: `work-db:work-db` RustcMetadata (45.402s) → `observation-contracts:observation-contracts` RustcMetadata (13.150s) → `completion:completion` RustcMetadata (54.008s) → `core:runtime` RustcMetadata (30.302s) → `app:app` RustcMetadata (117.420s) → `core:engine_lib` Rustc (3.527s) → `core:coordinator_inbox_live_test` Rustc (77.043s).
- Baseline 2: `work-db:work_db_test_support` RustcMetadata (40.649s) → `observation-contracts:observation_contracts_test_support` RustcMetadata (4.182s) → `completion:completion_test_support` RustcMetadata (34.072s) → `core:runtime_test_support` Rustc (55.863s) → `app:app_test` Rustc (125.685s).
- Baseline 3: `work-db:work-db` RustcMetadata (33.071s) → `progression-brief:progression-brief` RustcMetadata (13.446s) → `execution-runner:execution-runner` RustcMetadata (13.453s) → `core:runtime` RustcMetadata (97.278s) → `app:app` Rustc (108.925s) → `core:coordinator_inbox_live_test` Rustc (75.145s).
- Head 1: `work-db:work-db` RustcMetadata (13.692s) → `progression-brief:progression-brief` RustcMetadata (4.228s) → `execution-runner:execution-runner` RustcMetadata (13.014s) → `core:runtime` RustcMetadata (19.933s) → `app:app` Rustc (38.990s) → `core:coordinator_inbox_live_test` Rustc (62.698s).
- Head 2: `work-db:work-db` RustcMetadata (13.707s) → `live-worker-state:live-worker-state` RustcMetadata (4.578s) → `completion:completion` RustcMetadata (9.402s) → `core:runtime` RustcMetadata (25.208s) → `app:app` Rustc (32.178s) → `core:coordinator_inbox_live_test` Rustc (109.171s).
- Head 3: `work-db:work-db` RustcMetadata (16.988s) → `observation-contracts:observation-contracts` RustcMetadata (4.287s) → `completion:completion` RustcMetadata (8.698s) → `core:runtime` RustcMetadata (13.791s) → `app:app` Rustc (37.911s) → `core:coordinator_inbox_live_test` Rustc (116.428s).

## Fixture-runtime regression and required split

A supplemental comparison used main at `1ac2bb0c66619162e60f008c74754235854423dc` and its single-library descendant `8d98742d93011a8603cf39bf29f5349f137c720a`. Both ran the identical command on the same host and configured remote pool, with all caches enabled:

```sh
bazel test //tools/boss/engine/work-db:work_db_test --test_filter=tests::t01:: --runs_per_test=3
```

Both commands exited 0 and actually executed all 60 matching tests three times across eight shards (24 shard-runs per tree). The table sums the Rust test harness durations across the eight parallel shards of each repeat; these are execution seconds, not elapsed Bazel build time or CPU seconds. Compilation and queue time are excluded.

| Tree                                      | Repeat 1 | Repeat 2 | Repeat 3 | Median |
| ----------------------------------------- | -------: | -------: | -------: | -----: |
| Baseline with implicit cached opening     |    7.70s |    7.11s |    7.66s |  7.66s |
| Single library, direct production opening |   26.59s |   24.75s |   23.82s | 24.75s |

Observed median test execution increased 17.09s (+223.11%). These small filtered runs include per-process template initialization, and shared-worker load still varies; they are not an estimate of the full-suite penalty. The source change explains the lost optimization: the former test/feature branch copied a migrated schema, whereas each direct test call now executes production migrations. The compile measurements alone therefore do not establish an end-to-end improvement.

The current patch changes 34 files. An inventory finds direct `WorkDb::open` calls in 430 Rust files under `tools/boss`, including 215 in work-db. This is a conservative candidate inventory, not a claim that every call needs migration: production callers and tests already using the production library must retain production semantics. Even the work-db-only fixture migration exceeds a roughly 40-file feature PR. Use two PRs:

1. Add the explicitly named cached opener under the existing test-support configuration, initially delegating to the existing cached `WorkDb::open`, and mechanically migrate only test callers already receiving that cached behavior. Keep the existing feature, both libraries, production opening and assertions unchanged. Audit callers by their Bazel dependency/configuration, not filename alone.
2. After that prerequisite lands on main, integrate the unconditional helpers and alias, replacing the forwarding helper with its explicit cached implementation. Verify cached fixture runtime is retained and rerun compile and binary-size comparisons on a common baseline.

The prerequisite is a coordinated call-site rename with no intended behavior change. It can use the documented mechanical-refactor file-count exception; combining it with the alias behavior change cannot. No production caching shortcut, type shadowing or broad public-module exposure is needed.

Runtime comparison invocations: baseline `42c79e2a-5271-476d-a710-25cb29c4f7e5`; single library `ed4cb121-51ae-40a2-83a8-7044b913ce27`.

## Release binary size

Both builds exited 0 using:

```sh
bazel build --config=release --compilation_mode=opt --remote_download_outputs=toplevel //tools/boss/engine/core:engine
```

The same optimized Darwin arm64 engine executable is 119,435,536 bytes at baseline and 119,352,512 bytes with the change: -83,024 bytes (-0.0695%). This is file size, not the virtual address-space size reported by Mach-O tools. The source probe edits were restored before measuring size. This is not a Linux binary-size measurement.

## Feature behavior audit

| Former feature gate                                                                                          | Result                                                                                                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `create_entities::WorkDb::open`: memory template and seeding a new file                                      | Production opening always retains cold migration/startup semantics. `test_support::open_with_cached_schema` explicitly supplies the old cached fixture behavior; template tests call it. Existing databases, orphan journals and failed seeding take the migration path. Existing `test_support::open_db` keeps its explicit template-copy behavior. Direct test calls to `WorkDb::open` now exercise production startup too. |
| `review_guide_sources::load_packet` pre-read callback                                                        | The thread-local hook is compiled unconditionally in its hidden support module. It defaults to empty and production installs no callback. Fixture code can still install a one-shot callback.                                                                                                                                                                                                                                 |
| `PrStateChecker::merged_parent_deletions`                                                                    | Hidden trait method is always available, retaining the existing empty default. No production call site is added.                                                                                                                                                                                                                                                                                                              |
| `FakePrStateChecker`, `insert_question`, `is_lint_check`                                                     | Hidden support definitions/re-exports preserve callers; no startup side effect.                                                                                                                                                                                                                                                                                                                                               |
| Automation, coordinator, execution bookmark, PR flow, proposal, review, run-row and work-tree helper methods | Always compiled, individually hidden, in private modules named `test_support` beside the internals they use. No automatic production invocation.                                                                                                                                                                                                                                                                              |
| Top-level `test_support`, `db_helpers`, schema template and resource/logging fixtures                        | Always available under the hidden support API. Template creation, logging setup and resource reporting still require an explicit fixture call. Ordinary module declarations replace the two path overrides.                                                                                                                                                                                                                   |
| Cargo feature dependencies                                                                                   | `libc`, `tempfile`, `tracing-subscriber` and rusqlite backup support are ordinary dependencies. The nine consumer feature opt-ins are removed. Hermetic Cargo update and Bazel module resolution both exited 0 without lockfile changes.                                                                                                                                                                                      |

The first two rows are the only gates that changed the body of an existing operation. The remaining gates controlled API availability. No production module was made wholesale public. The Bazel compatibility label is a test-only alias of the production library, preserving its visibility. Existing BUILD aliases already import it as `boss_work_db`, so consumers require no Rust import migration.

## Behavioral validation

The focused Bazel test run, with the same Clippy aspect, passed all three targets: `work_db_test` (5,048 tests across eight shards), `storage_behavior_test` (9 tests), and `work-db-test-support_test` (5 tests). The storage behavior fixture now depends on the legacy alias while using the production `WorkDbFixtures` extension trait, checking type interoperability through compilation and behavior. The new startup test compares actual schema and migration-ledger contents across production file/memory and cached memory databases and verifies persistence after reopening. Existing cached-fixture tests cover independent state, WAL/foreign-key settings, existing files, orphan journals and concurrent seeders.

## Additional test observation

The full test run observed one failing attempt of `spoke-adapter:integration_test`: `regressions::unanswered_sweep_queries_reuse_their_commands` saw zero status commands at the peer instead of one (exit 101). The automatic second attempt passed on the same head. An isolated `bazel test //tools/boss/engine/spoke-adapter:integration_test --test_filter=regressions::unanswered_sweep_queries_reuse_their_commands` also exited 0 and executed the test successfully.

Classified as an unrelated, nontrivial test-synchronization issue: the unchanged test waits for `command_waits_for` to report an armed wait before advancing virtual time, then reads `Peer::commands` without establishing peer delivery. Database creation finishes before these command waits begin. The passing same-head attempts establish that the failure is intermittent; they do not prove the synchronization is correct. A separate synchronization fix is proposed rather than changing transport tests in this storage compilation experiment. No retry setting, timeout or assertion was changed.

## Measurement invocation IDs

These identify the six Bazel profiles and JSON execution logs used above; the report contains their extracted measurements.

| Sample     | Bazel invocation                       |
| ---------- | -------------------------------------- |
| baseline/1 | `f6ee19cb-42d0-42f3-a9a7-358460465626` |
| baseline/2 | `d5de901f-d53c-44ce-81de-a61d5d1e3f96` |
| baseline/3 | `5dc1fdb7-d950-4b82-8c90-4fc92939174a` |
| head/1     | `e89704c4-db36-49e8-9dc6-9d851ab806c2` |
| head/2     | `dca4f83f-c992-417e-8afe-40bfede8509d` |
| head/3     | `138f06ca-d95a-45bf-9924-eb167037489e` |
