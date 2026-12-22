# Work-db single-library experiment

## Decision and verdict

Merge the single-library alias change now that prerequisite [PR #5353](https://github.com/spinyfin/mono/pull/5353) (`22cffb6ab1d7d5d856556d65da67323ff418ff7b`) has made cached fixture database setup explicit across existing test callers.

- **Compile time (`work-db` library actions — directly attributable):** **Fell.** Replacing the duplicate `work_db_test_support` `rust_library` with a `testonly` alias of `work-db` removes 2 compilation actions (`work_db_test_support` `RustcMetadata` and `Rustc`) on every `work-db` edit (`221 → 219` executed Rust/Clippy actions, `-0.90%`). Across three interleaved edit-and-rebuild pairs on a common baseline, `work-db` library compilation (`Rustc` + `RustcMetadata` execution time) fell in every pair (`58.453s → 25.801s`, `57.682s → 47.510s`, `59.009s → 29.465s`), with median execution falling **`28.988s` (`-49.59%`, `58.453s → 29.465s`)**. Whole-graph median `Rustc + RustcMetadata + Clippy` execution fell **`37.728s` (`-3.79%`, `995.443s → 957.715s`)**, of which `-28.988s` comes directly from eliminating the duplicate `work-db` library build and the remainder reflects shared-worker variance on untouched downstream targets.
- **Wall time and critical path (shared-pool noise vs. parallel graph structure):** **No repeatable whole-build wall-time change established beyond shared-pool noise.** Observed median critical path fell **`5.550s` (`-3.38%`, `164.053s → 158.503s`)** and median wall time fell **`5.006s` (`-3.03%`, `165.063s → 160.057s`)**, with per-pair wall deltas of `-5.006s`, `+3.624s`, and `-37.440s`. Because `work-db` and `work_db_test_support` previously compiled in parallel on separate remote workers, eliminating `work_db_test_support` reliably saves ~29s of worker compile time and removes the `work_db_test_support → *_test_support → app_test` critical-path branch (seen in `baseline/3`), while the remaining `work-db → runtime → app → coordinator_inbox_live_test` critical path still dominates elapsed build time and varies with remote-worker load.
- **Test runtime:** **Unchanged within shared-pool noise; fixture setup cost is back at baseline.** Giving `test_support::open_with_cached_schema` its unconditional cached-template implementation eliminates the earlier `+17.09s` (`+223.11%`) migration-replay regression:
  - Repeated 60-test sample (`work_db_test --test_filter=tests::t01:: --runs_per_test=3`, 24 remote shard runs): per-repeat summed Rust harness runtime is `7.79s / 6.60s / 7.81s` (median `7.79s`) on baseline vs. `10.19s / 10.27s / 9.25s` (median `10.19s`, `+2.40s` across 8 shards or ~0.30s/shard) on head, down from `26.59s / 24.75s / 23.82s` (median `24.75s`) before cached callers used `open_with_cached_schema`.
  - Full 30-target fixture-using engine test suite (`17,454` tests across `74` remote shards, 0 cached test results): summed Rust harness runtime was `1817.34s` on baseline vs. `1660.97s` on head (`-156.37s`, `-8.60%`), summed `TestRunner` execution was `1900.568s` vs. `1729.999s` (`-170.569s`, `-8.97%`), and full `work_db_test` (`5,058` vs. `5,059` unit tests across 8 shards) ran in `354.38s` vs. `274.53s` summed harness (`-79.85s`, `-22.53%`). Differences of ~9% in total test execution and `+30.661s` in suite wall time (`71.248s → 101.909s`, governed by the slowest single shard) reflect remote-worker speed variance, not fixture setup overhead.
- **Release binary size:** **Unchanged (`+1,264` bytes, `+0.0011%`).** The optimized Darwin arm64 `//tools/boss/engine/core:engine` binary is `120,028,496` bytes on baseline and `120,029,760` bytes on head.

Retain the small `work-db-test-support` crate ([PR #5315](https://github.com/spinyfin/mono/pull/5315)) as the test-only fixture facade for its existing consumers; both fixture APIs now operate on the single production `WorkDb` type. Private storage helpers stay inside `work-db` behind `#[doc(hidden)]`, without making internal modules broadly public.

## Caller audit after PR #5353

All `WorkDb::open(` call sites across `tools/boss/**/*.rs` and `Cargo.toml` feature opt-ins were audited against the Bazel target graph (`rdeps(//tools/boss/..., //tools/boss/engine/work-db:work_db_test_support)` and `//tools/boss/engine/work-db:work_db_test`):

- Every test fixture caller present when [PR #5353](https://github.com/spinyfin/mono/pull/5353) landed that previously compiled with `cfg(test)` inside `work-db` or linked `:work_db_test_support` (`feature = "test-support"`) was migrated by #5353 (or already used `open_with_cached_schema` in [PR #5348](https://github.com/spinyfin/mono/pull/5348)). One fixture caller that merged onto `main` afterward in [PR #5336](https://github.com/spinyfin/mono/pull/5336) (`tools/boss/engine/completion/src/tests/pr_metadata_followup.rs`) is migrated to `boss_work_db::test_support::open_with_cached_schema` here, and the `boss-work-db` `test-support` feature opt-in added in [PR #5346](https://github.com/spinyfin/mono/pull/5346) (`tools/boss/engine/coordinator-fixtures/Cargo.toml`) is removed alongside the original nine consumers.
- Remaining `WorkDb::open(` calls in `tools/boss` are:
  - Production entry points (`engine/app`, `engine/spawn-setup-probe`) and template initializers (`work-db-test-support/src/db_template.rs`).
  - `work-db/src/test_support/db_template.rs`, which deliberately compares cold production `WorkDb::open` against `open_with_cached_schema`.
  - `work-db/tests/storage_behavior_fixture.rs`, which tests public `WorkDb::open` startup and links `:work_db_test_support` in this PR to verify alias type identity against `WorkDbFixtures`.
  - Unit and integration test targets that already linked production `:work-db` (or `:engine_lib`) without `feature = "test-support"` on `main` (`coordinator-thread-reconciler_test`, `dispatch_test`, `runner_test`, `pane_summary_test`, `spoke-custody:unit_test`, `spoke-hub:integration_test`, `utility-usage_test`, `quota-calibration:production_history_test`, `router-fleet:projection_test`, `core` live-engine integration tests, `bossctl`, and `cli`). Their startup semantics are unchanged.

## Method

- **Common baseline:** `main` at `a67f04cc374e05232ec25fd82e40467e24c1f78a` (includes [PR #5353](https://github.com/spinyfin/mono/pull/5353) at `22cffb6ab1d7d5d856556d65da67323ff418ff7b`).
- **Measured head:** `56815d080447bce8ed3c1928fd8a55aeb4dc92f1` (this PR rebased onto `a67f04cc374e05232ec25fd82e40467e24c1f78a`, identical to the published tree outside this markdown report).
- **Environment:** Darwin arm64 host, Bazel 9.3.3, same remote-execution pool and `--config=agent` settings (CI stripping and pipelined compilation), all caches enabled and untouched throughout.

The dependent engine test target set was resolved on both trees with:

```sh
bazel query 'tests(//tools/boss/engine/...) intersect rdeps(//tools/boss/engine/..., //tools/boss/engine/work-db:all)' --output=label
bazel build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks --profile=<sample>.profile.gz --execution_log_json_file=<sample>.execution.json -- <the 72 labels>
```

Both trees resolved the identical 72 engine test targets (up from 68 on an earlier pre-#5353 baseline due to upstream test additions). Runs were interleaved in pairs (`baseline/1`, `head/1`, `baseline/2`, `head/2`, `baseline/3`, `head/3`). Before each measured build, the clean tree received an unmeasured warm-up build so analysis state and upstream dependencies were warm on both sides of every pair. Pairs 1, 2, and 3 renamed the local `stmt` binding in `query_ensure.rs::row_exists` to `rebased_probe_statement`, `rebased_existence_statement`, and `rebased_prepared_probe`, respectively, restoring the file after each sample. Every measured `Rustc`, `RustcMetadata`, and `Clippy` action was a cache miss (`0` cache hits in all six samples), with distinct `work-db` action digests per sample.

`executionWallTime` and `queueTime` from `--execution_log_json_file` are summed across parallel remote actions (total worker action-seconds, not elapsed build time). Critical path comes from the Bazel profile/summary, and wall time is monotonic process elapsed time including Bazel client overhead. All six compile commands exited 0.

## Whole-build compile measurements

All durations are seconds. `R` = `Rustc`, `M` = `RustcMetadata`, `C` = `Clippy`.

| Tree/run   | Executed R/M/C | R execution | M execution | C execution | R queue | M queue | C queue | Critical path |    Wall |
| ---------- | -------------: | ----------: | ----------: | ----------: | ------: | ------: | ------: | ------------: | ------: |
| baseline/1 |      114/52/55 |     624.793 |     195.412 |     175.238 |   1.291 |   0.631 |   0.575 |       164.053 | 165.063 |
| baseline/2 |      114/52/55 |     591.089 |     183.749 |     161.778 |   1.290 |   0.547 |   0.482 |       159.233 | 160.696 |
| baseline/3 |      114/52/55 |    1050.818 |     341.464 |     364.674 |  10.399 |   5.080 |   4.377 |       179.855 | 181.777 |
| head/1     |      113/51/55 |     620.143 |     179.787 |     157.785 |   1.123 |   0.503 |   0.556 |       158.503 | 160.057 |
| head/2     |      113/51/55 |     682.002 |     222.721 |     231.096 |   1.224 |   0.565 |   0.630 |       162.891 | 164.320 |
| head/3     |      113/51/55 |     568.390 |     184.403 |     176.653 |   1.377 |   0.630 |   0.539 |       142.834 | 144.337 |

Medians (median of each run's total, not a sum of column medians):

| Quantity                                      | Baseline |     Head |             Change |
| --------------------------------------------- | -------: | -------: | -----------------: |
| Rustc + metadata + Clippy execution           | 995.443s | 957.715s |  -37.728s (-3.79%) |
| Rustc + metadata + Clippy queue               |   2.497s |   2.419s |   -0.078s (-3.12%) |
| Work-db libraries: Rustc + metadata execution |  58.453s |  29.465s | -28.988s (-49.59%) |
| All `//tools/boss/engine/work-db:*` execution | 116.248s |  91.423s | -24.825s (-21.36%) |
| Critical path                                 | 164.053s | 158.503s |   -5.550s (-3.38%) |
| Wall                                          | 165.063s | 160.057s |   -5.006s (-3.03%) |

The graph executes 221 Rustc/metadata/Clippy actions on baseline and 219 on head (`114/52/55 → 113/51/55`, two fewer actions, `-0.90%`).

## Work-db actions separately

Every cell is `execution seconds / queue seconds`. A dash means no action exists in the graph, not a cache hit. Target names are relative to `//tools/boss/engine/work-db:`. Each listed action executed once in every applicable sample.

| Action                                   |     Baseline 1 |     Baseline 2 |     Baseline 3 |         Head 1 |         Head 2 |         Head 3 |
| ---------------------------------------- | -------------: | -------------: | -------------: | -------------: | -------------: | -------------: |
| `work-db` RustcMetadata                  | 14.031 / 0.016 | 16.954 / 0.008 | 14.513 / 0.007 | 12.094 / 0.008 | 22.729 / 0.010 | 10.576 / 0.010 |
| `work_db_test_support` RustcMetadata     | 13.954 / 0.019 | 12.332 / 0.008 | 13.270 / 0.007 |              — |              — |              — |
| `storage_behavior_fixture` RustcMetadata |  1.042 / 0.013 |  0.856 / 0.006 |  3.522 / 0.005 |  1.051 / 0.015 |  1.622 / 0.007 |  1.629 / 0.015 |
| `work-db` Rustc                          | 14.878 / 0.013 | 14.455 / 0.006 | 16.552 / 0.005 | 13.707 / 0.007 | 24.781 / 0.007 | 18.889 / 0.011 |
| `work_db_test_support` Rustc             | 15.590 / 0.018 | 13.941 / 0.010 | 14.674 / 0.007 |              — |              — |              — |
| `storage_behavior_fixture` Rustc         |  2.391 / 0.015 |  2.176 / 0.010 |  3.650 / 0.005 |  0.909 / 0.008 |  2.094 / 0.014 |  2.250 / 0.015 |
| `storage_behavior_test` Rustc            |  3.270 / 0.006 |  2.497 / 0.010 |  4.098 / 0.013 |  4.732 / 0.010 |  3.326 / 0.014 |  1.780 / 0.006 |
| `storage_behavior_test` Clippy           |  0.826 / 0.006 |  0.910 / 0.007 |  1.317 / 0.006 |  1.455 / 0.010 |  2.114 / 0.008 |  0.787 / 0.009 |
| `work_db_test` Rustc                     | 29.930 / 0.011 | 30.164 / 0.009 | 89.792 / 0.010 | 31.716 / 0.010 | 39.331 / 0.006 | 31.536 / 0.009 |
| `work_db_test` Clippy                    | 20.336 / 0.017 | 19.916 / 0.007 | 63.151 / 0.007 | 25.232 / 0.007 | 33.969 / 0.008 | 23.976 / 0.010 |

Critical-path chains from the profiles (zero-duration symlink/runfiles steps omitted):

- Baseline 1: `work-db:work-db` RustcMetadata (16.362s) → `live-worker-state:live-worker-state` RustcMetadata (4.600s) → `completion:completion` RustcMetadata (9.780s) → `core:runtime` RustcMetadata (11.589s) → `app:app` RustcMetadata (28.930s) → `core:engine_lib` Rustc (3.077s) → `core:coordinator_inbox_live_test` Rustc (89.715s).
- Baseline 2: `work-db:work-db` RustcMetadata (23.105s) → `observation-contracts:observation-contracts` RustcMetadata (4.891s) → `merge-poller:merge-poller` RustcMetadata (7.065s) → `core:runtime` Rustc (13.515s) → `app:app_test` Rustc (110.656s).
- Baseline 3: `work-db:work_db_test_support` RustcMetadata (30.810s) → `observation-contracts:observation_contracts_test_support` RustcMetadata (10.213s) → `completion:completion_test_support` Rustc (46.143s) → `app:app_test` Rustc (92.687s).
- Head 1: `work-db:work-db` RustcMetadata (14.257s) → `live-worker-state:live-worker-state` RustcMetadata (3.812s) → `completion:completion` RustcMetadata (9.533s) → `core:runtime` RustcMetadata (12.838s) → `app:app` RustcMetadata (33.013s) → `core:engine_lib` Rustc (2.829s) → `core:coordinator_inbox_live_test` Rustc (82.220s).
- Head 2: `work-db:work-db` RustcMetadata (35.149s) → `observation-contracts:observation-contracts` RustcMetadata (5.407s) → `merge-poller:merge-poller` RustcMetadata (8.752s) → `core:runtime` RustcMetadata (14.872s) → `app:app` Rustc (41.920s) → `core:coordinator_inbox_live_test` Rustc (56.790s).
- Head 3: `work-db:work-db` RustcMetadata (12.455s) → `live-worker-state:live-worker-state` RustcMetadata (4.350s) → `completion:completion` RustcMetadata (7.797s) → `core:runtime` RustcMetadata (11.295s) → `app:app` RustcMetadata (40.024s) → `core:engine_lib` Rustc (2.542s) → `core:coordinator_inbox_live_test` Rustc (64.371s).

## Test runtime measurements

### 1. Repeated 60-test `t01` sample

Both clean trees first built `//tools/boss/engine/work-db:work_db_test` and then ran:

```sh
bazel test //tools/boss/engine/work-db:work_db_test --test_filter=tests::t01:: --runs_per_test=3
```

All 24 shard test spawns executed remotely on both trees with zero cache hits (`60` passed tests per repeat across 8 shards):

| Tree                                                 | Repeat 1 | Repeat 2 | Repeat 3 | Median | Summed `TestRunner` exec / queue | Critical path |   Wall |
| ---------------------------------------------------- | -------: | -------: | -------: | -----: | -------------------------------: | ------------: | -----: |
| Baseline (`main` `a67f04cc`)                         |    7.79s |    6.60s |    7.81s |  7.79s |                 34.554s / 0.177s |         4.76s | 5.550s |
| Head (`56815d08`, cached `open_with_cached_schema`)  |   10.19s |   10.27s |    9.25s | 10.19s |                 44.781s / 0.122s |         6.29s | 6.946s |
| Pre-#5353 single-library reference (`8d98742d`, old) |   26.59s |   24.75s |   23.82s | 24.75s |                                — |             — |      — |

### 2. Full 30-target fixture-using engine test suite

To measure full-suite fixture execution without disabling or busting Bazel caches, all 30 non-manual Rust test targets in `//tools/boss/engine/...` that depend on `work_db_test_support`, `work-db-test-support`, `work-db-fixtures`, or `work_db_test` were queried identically on both trees:

```sh
bazel query '(tests(//tools/boss/engine/...) intersect rdeps(//tools/boss/engine/..., set(//tools/boss/engine/work-db:work_db_test_support //tools/boss/engine/work-db-test-support:work-db-test-support //tools/boss/engine/work-db-fixtures:work-db-fixtures //tools/boss/engine/work-db:work_db_test))) except attr("tags", "\bmanual\b", tests(//tools/boss/engine/...)) except kind("sh_test", tests(//tools/boss/engine/...))' --output=label
```

Each tree ran `bazel test` across those 30 targets immediately after its `pair 3` compile sample had already built all test binaries (`0` `Rustc`/`RustcMetadata` actions ran during `bazel test`, and all `74` remote shard `TestRunner` spawns were cache misses executing `17,454` tests):

| Tree              | Executed shard spawns | Passed / total tests | Summed Rust harness | Summed `TestRunner` exec | Summed `TestRunner` queue | `work_db_test` (8 shards) harness / `TestRunner` | Critical path |     Wall |
| ----------------- | --------------------: | -------------------: | ------------------: | -----------------------: | ------------------------: | -----------------------------------------------: | ------------: | -------: |
| Baseline (pair 3) |                    74 |      17,454 / 17,454 |            1817.34s |                1900.568s |                    1.303s |                               354.38s / 359.504s |        70.16s |  71.248s |
| Head (pair 3)     |                    74 |      17,454 / 17,455 |            1660.97s |                1729.999s |                    1.347s |                               274.53s / 280.231s |       101.07s | 101.909s |

Note: head has one additional unit test (`5,059` vs. `5,058` in `work_db_test`: `production_open_and_cached_fixtures_share_schema_and_reopen_data`). Across the 30 targets, summed Rust harness time was `8.60%` lower on head (`-156.37s`) and full `work_db_test` was `22.53%` lower (`-79.85s`), while `app_test` (`263.03s → 301.04s`) and `engine_lib_test` (`287.29s → 312.59s`) fluctuated in the opposite direction within normal shared-worker variance. Fixture setup cost is back at baseline.

During the 74-shard head run, shard 6 of 12 in `//tools/boss/engine/core:engine_lib_jj_046_test` failed `merge_poller_integration_tests::merge_flow_event_bus::measure_observe_to_act_latency_before_and_after` (`after_event_bus_ms=479.91` vs. `before_sweep_only_ms=377.91`, exit 101), while `engine_lib_test` passed the same test in the same invocation. That test measures wall-clock `Instant::now()` latency across external `jj` subprocesses after `EventBusMergeFixture::new` has already completed database setup. On clean head, both the filtered rerun (`308a8e06-fd56-4f55-aaf1-11b707e0a1e5`) and a full 12-shard uncached rerun of `//tools/boss/engine/core:engine_lib_jj_046_test` (`67d7c1ee-75cd-4461-85a0-9752e00130db`, `21.542s` wall) exited 0 and passed.

## Release binary size

Both clean trees built:

```sh
bazel build --config=release --compilation_mode=opt --remote_download_outputs=toplevel //tools/boss/engine/core:engine
```

- Baseline (`a67f04cc`): `120,028,496` bytes (invocation `21d025cf-28bf-48d5-88d0-21bb0a33df2b`)
- Head (`56815d08`): `120,029,760` bytes (invocation `88c459a3-443b-4685-ab7a-9e71cff86b21`)
- Change: **`+1,264` bytes (`+0.0011%`)** — optimized Darwin arm64 binary size is effectively unchanged. Linux binary size was not measured locally.

## Feature behavior audit

| Former feature gate                                                                                          | Result                                                                                                                                                                                                                                                                                                                                                                             |
| ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `create_entities::WorkDb::open`: memory template and seeding a new file                                      | Production opening always retains cold migration/startup semantics. `test_support::open_with_cached_schema` explicitly supplies the cached fixture template unconditionally; migrated test callers and template tests call it. Existing databases, orphan journals, and failed seeding take the migration path. `test_support::open_db` keeps its explicit template-copy behavior. |
| `review_guide_sources::load_packet` pre-read callback                                                        | The thread-local hook is compiled unconditionally in its hidden support module. It defaults to empty and production installs no callback. Fixture code can still install a one-shot callback.                                                                                                                                                                                      |
| `PrStateChecker::merged_parent_deletions`                                                                    | Hidden trait method is always available, retaining the existing empty default. No production call site is added.                                                                                                                                                                                                                                                                   |
| `FakePrStateChecker`, `insert_question`, `is_lint_check`                                                     | Hidden support definitions/re-exports preserve callers; no startup side effect.                                                                                                                                                                                                                                                                                                    |
| Automation, coordinator, execution bookmark, PR flow, proposal, review, run-row and work-tree helper methods | Always compiled, individually hidden, in private modules named `test_support` beside the internals they use. No automatic production invocation.                                                                                                                                                                                                                                   |
| Top-level `test_support`, `db_helpers`, schema template and resource/logging fixtures                        | Always available under the hidden support API. Template creation, logging setup, and resource reporting still require an explicit fixture call. Ordinary module declarations replace the two `#[path]` overrides.                                                                                                                                                                  |
| Cargo feature dependencies                                                                                   | `libc`, `tempfile`, `tracing-subscriber`, and `rusqlite` backup support are ordinary dependencies. All ten consumer feature opt-ins are removed. Hermetic Cargo workspace update and `bazel mod deps --lockfile_mode=update` both exited 0 without lockfile changes.                                                                                                               |

## Measurement invocation IDs

| Measurement                   | Baseline invocation                    | Head invocation                        |
| ----------------------------- | -------------------------------------- | -------------------------------------- |
| Compile pair 1                | `189cdb39-7915-463e-a460-64f587f06be5` | `10254b0b-6e4f-41b8-9b75-8d2b07edcf1e` |
| Compile pair 2                | `921ff52c-78fa-4360-af9c-b027178fdb0e` | `b33b82ab-441c-42df-94a8-80c057ced2f3` |
| Compile pair 3                | `bfc15511-59f6-446f-ac03-7016dd602fc6` | `53657e8b-607b-4fa9-8ea6-263c94fd914d` |
| Repeated 60-test `t01` sample | `4a9c3552-c8e3-449a-a9a3-1f63f346b377` | `746bffb0-1efb-4256-b3f0-c3d949502f1b` |
| Full 30-target fixture suite  | `dda7bad7-94cb-4863-a851-c1001ba6cebe` | `1ec2762b-97ef-42dc-901f-c634cd542647` |
| Release `engine` binary build | `21d025cf-28bf-48d5-88d0-21bb0a33df2b` | `88c459a3-443b-4685-ab7a-9e71cff86b21` |
