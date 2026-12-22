# Work-db single-library experiment

## Decision and verdict

Merge the single-library alias change now that prerequisite [PR #5353](https://github.com/spinyfin/mono/pull/5353) (`22cffb6ab1d7d5d856556d65da67323ff418ff7b`) has made cached fixture database setup explicit across existing test callers.

- **Compile time (`work-db` library actions — directly attributable):** **Fell.** Replacing the duplicate `work_db_test_support` `rust_library` with a `testonly` alias of `work-db` removes 2 compilation actions (`work_db_test_support` `RustcMetadata` and `Rustc`) on every `work-db` edit (`223 → 221` executed Rust/Clippy actions, `-0.90%`). Across three interleaved edit-and-rebuild pairs on a common baseline (`e8dbac14` vs. `f390e77b`), `work-db` library compilation (`Rustc` + `RustcMetadata` execution time) fell in every pair (`51.587s → 25.417s`, `54.346s → 22.939s`, `50.787s → 28.469s`), with median execution falling **`26.170s` (`-50.73%`, `51.587s → 25.417s`)**. Whole-graph median `Rustc + RustcMetadata + Clippy` execution fell **`38.955s` (`-4.28%`, `911.076s → 872.121s`)**, of which `-26.170s` comes directly from eliminating the duplicate `work-db` library build and the remainder reflects shared-worker variance on untouched downstream targets.
- **Wall time and critical path (shared-pool noise vs. parallel graph structure):** **No repeatable whole-build wall-time change established beyond shared-pool noise.** Observed median critical path fell **`5.700s` (`-4.23%`, `134.910s → 129.210s`)** and median wall time fell **`5.677s` (`-4.16%`, `136.312s → 130.636s`)**, with per-pair wall deltas of `+8.039s`, `-5.676s`, and `-0.733s`. Because `work-db` and `work_db_test_support` previously compiled in parallel on separate remote workers, eliminating `work_db_test_support` reliably saves ~26s of worker compile time per `work-db` edit, while the remaining `work-db → live-worker-state/observation-contracts → completion/merge-poller → runtime → app → coordinator_inbox_live_test` critical path still dominates elapsed build time and varies with remote-worker load.
- **Test runtime:** **Unchanged within shared-pool noise; fixture setup cost is at baseline.** Giving `test_support::open_with_cached_schema` its unconditional cached-template implementation keeps fixture setup fast:
  - Repeated 60-test sample (`work_db_test --test_filter=tests::t01:: --runs_per_test=3`, 24 remote test shard spawns): per-repeat summed `TestRunner` execution is `11.41s / 11.97s / 11.16s` (median `11.41s`, total `34.540s`) on baseline vs. `11.66s / 11.39s / 12.06s` (median `11.66s`, total `35.108s`, `+0.568s` / `+1.64%`) on head.
  - Full 30-target fixture-using engine test suite (`74` uncached remote shard test spawns, excluding `test.xml` wrapper spawns): summed `TestRunner` execution was `1751.514s` on baseline vs. `1701.713s` on head (`-49.801s`, `-2.84%`), full `work_db_test` (8 shards) ran in `292.590s` vs. `246.732s` (`-45.858s`, `-15.67%`), critical path was `100.17s` vs. `96.21s`, and wall time was `101.184s` vs. `97.212s`.
- **Release binary size:** **Unchanged / slightly smaller (`-96,848` bytes, `-0.0803%`).** The optimized Darwin arm64 `//tools/boss/engine/core:engine` binary is `120,610,720` bytes on baseline and `120,513,872` bytes on head.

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

- **Common baseline:** `main` at `e8dbac14cfbd2aa21b21fd9fe3ddf675ca23e5a7` (includes [PR #5353](https://github.com/spinyfin/mono/pull/5353), [PR #5346](https://github.com/spinyfin/mono/pull/5346), and [PR #5336](https://github.com/spinyfin/mono/pull/5336)).
- **Measured head:** `f390e77b5a5f021078e41936b76c7f852bf3d34e` (PR #5350 head `4b91817b` plus the comment fix on `force_updated_at_for_test` in `tools/boss/engine/work-db/src/run_rows.rs`, identical to the published tree outside this markdown report).
- **Environment:** Darwin arm64 host, Bazel 9.3.3, same remote-execution pool and `--config=agent` settings (CI stripping and pipelined compilation), all caches enabled and untouched throughout.

The dependent engine test target set was resolved on both trees with:

```sh
bazel query 'tests(//tools/boss/engine/...) intersect rdeps(//tools/boss/engine/..., //tools/boss/engine/work-db:all)' --output=label
bazel build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks --profile=<sample>.profile.gz --execution_log_json_file=<sample>.execution.json -- <the 72 labels>
```

Both trees resolved the identical 72 engine test targets. Runs were interleaved in pairs (`baseline/1`, `head/1`, `baseline/2`, `head/2`, `baseline/3`, `head/3`). Before each measured build, the clean tree received an unmeasured warm-up build so analysis state and upstream dependencies were warm on both sides of every pair. Pairs 1, 2, and 3 renamed the local `stmt` binding in `query_ensure.rs::row_exists` to `rev_probe_stmt_1`, `rev_probe_stmt_2`, and `rev_probe_stmt_3`, respectively, restoring the file after each sample. Every measured `Rustc`, `RustcMetadata`, and `Clippy` action was a cache miss (`0` cache hits in all six samples).

`executionWallTime` and `queueTime` from `--execution_log_json_file` are summed across parallel remote actions (total worker action-seconds, not elapsed build time). Critical path comes from the Bazel profile/summary, and wall time is monotonic process elapsed time including Bazel client overhead. All six compile commands exited 0.

## Whole-build compile measurements

All durations are seconds. `R` = `Rustc`, `M` = `RustcMetadata`, `C` = `Clippy`.

| Tree/run   | Executed R/M/C | R execution | M execution | C execution | R queue | M queue | C queue | Critical path |    Wall |
| ---------- | -------------: | ----------: | ----------: | ----------: | ------: | ------: | ------: | ------------: | ------: |
| baseline/1 |      115/53/55 |     552.912 |     183.075 |     153.304 |   0.404 |   0.222 |   0.132 |       145.310 | 146.824 |
| baseline/2 |      115/53/55 |     559.008 |     183.928 |     173.975 |   0.342 |   0.197 |   0.158 |       134.910 | 136.312 |
| baseline/3 |      115/53/55 |     575.693 |     178.386 |     156.997 |   0.251 |   0.140 |   0.031 |       127.690 | 129.082 |
| head/1     |      114/52/55 |     532.182 |     183.957 |     155.982 |   0.321 |   0.159 |   0.105 |       153.420 | 154.863 |
| head/2     |      114/52/55 |     579.848 |     171.952 |     166.787 |   0.320 |   0.127 |   0.080 |       129.210 | 130.636 |
| head/3     |      114/52/55 |     535.907 |     165.755 |     159.975 |   0.105 |   0.049 |   0.036 |       126.910 | 128.349 |

Medians (median of each run's total, not a sum of column medians):

| Quantity                                      | Baseline |     Head |             Change |
| --------------------------------------------- | -------: | -------: | -----------------: |
| Rustc + metadata + Clippy execution           | 911.076s | 872.121s |  -38.955s (-4.28%) |
| Rustc + metadata + Clippy queue               |   0.697s |   0.527s |  -0.170s (-24.39%) |
| Work-db libraries: Rustc + metadata execution |  51.587s |  25.417s | -26.170s (-50.73%) |
| All `//tools/boss/engine/work-db:*` execution | 109.603s |  85.950s | -23.653s (-21.58%) |
| Critical path                                 | 134.910s | 129.210s |   -5.700s (-4.23%) |
| Wall                                          | 136.312s | 130.636s |   -5.677s (-4.16%) |

The graph executes 223 Rustc/metadata/Clippy actions on baseline and 221 on head (`115/53/55 → 114/52/55`, two fewer actions, `-0.90%`).

## Work-db actions separately

Every cell is `execution seconds / queue seconds`. A dash means no action exists in the graph, not a cache hit. Target names are relative to `//tools/boss/engine/work-db:`. Each listed action executed once in every applicable sample.

| Action                                   |     Baseline 1 |     Baseline 2 |     Baseline 3 |         Head 1 |         Head 2 |         Head 3 |
| ---------------------------------------- | -------------: | -------------: | -------------: | -------------: | -------------: | -------------: |
| `work-db` RustcMetadata                  | 10.182 / 0.001 | 11.529 / 0.004 | 10.267 / 0.001 | 11.578 / 0.003 | 10.359 / 0.000 | 10.359 / 0.000 |
| `work_db_test_support` RustcMetadata     | 11.606 / 0.002 | 12.966 / 0.000 | 13.698 / 0.000 |              — |              — |              — |
| `storage_behavior_fixture` RustcMetadata |  1.064 / 0.000 |  0.977 / 0.001 | 0.937 / -0.001 |  2.304 / 0.011 |  2.404 / 0.001 | 1.365 / -0.001 |
| `work-db` Rustc                          | 17.407 / 0.002 | 12.332 / 0.000 | 12.824 / 0.000 | 13.839 / 0.001 | 12.580 / 0.002 | 18.110 / 0.000 |
| `work_db_test_support` Rustc             | 12.392 / 0.004 | 17.519 / 0.000 | 13.998 / 0.000 |              — |              — |              — |
| `storage_behavior_fixture` Rustc         |  1.958 / 0.004 |  1.700 / 0.005 |  1.110 / 0.000 |  2.012 / 0.016 |  2.076 / 0.012 | 2.087 / -0.001 |
| `storage_behavior_test` Rustc            |  2.510 / 0.002 |  1.985 / 0.015 | 1.777 / -0.001 |  4.102 / 0.002 | 1.714 / -0.001 |  2.826 / 0.012 |
| `storage_behavior_test` Clippy           |  1.361 / 0.002 |  1.328 / 0.000 |  0.823 / 0.000 |  1.022 / 0.000 |  1.823 / 0.000 |  0.672 / 0.000 |
| `work_db_test` Rustc                     | 30.786 / 0.001 | 29.232 / 0.002 | 35.828 / 0.000 | 28.419 / 0.001 | 30.325 / 0.003 | 30.911 / 0.000 |
| `work_db_test` Clippy                    | 20.337 / 0.002 | 17.592 / 0.003 | 18.624 / 0.002 | 18.394 / 0.001 | 24.669 / 0.000 | 22.708 / 0.000 |

Critical-path chains from the profiles (steps `>= 0.5s`):

- Baseline 1: `work-db:work-db` RustcMetadata (12.105s) → `live-worker-state:live-worker-state` RustcMetadata (3.711s) → `completion:completion` RustcMetadata (8.889s) → `core:runtime` RustcMetadata (11.728s) → `app:app` RustcMetadata (33.440s) → `core:engine_lib` RustcMetadata (2.501s) → `core:coordinator_inbox_live_test` Clippy (72.940s).
- Baseline 2: `work-db:work-db` RustcMetadata (13.471s) → `observation-contracts:observation-contracts` RustcMetadata (3.293s) → `merge-poller:merge-poller` RustcMetadata (8.769s) → `core:runtime` RustcMetadata (12.430s) → `app:app` RustcMetadata (31.607s) → `core:engine_lib` Rustc (2.644s) → `core:coordinator_inbox_live_test` Rustc (62.603s).
- Baseline 3: `work-db:work-db` RustcMetadata (12.137s) → `observation-contracts:observation-contracts` RustcMetadata (3.975s) → `completion:completion` RustcMetadata (7.896s) → `core:runtime` RustcMetadata (11.101s) → `app:app` Rustc (38.338s) → `core:coordinator_inbox_live_test` Rustc (54.243s).
- Head 1: `work-db:work-db` RustcMetadata (13.478s) → `live-worker-state:live-worker-state` RustcMetadata (4.498s) → `completion:completion` RustcMetadata (9.288s) → `core:runtime` RustcMetadata (10.858s) → `app:app` Rustc (36.982s) → `core:coordinator_inbox_live_test` Rustc (78.317s).
- Head 2: `work-db:work-db` RustcMetadata (12.171s) → `observation-contracts:observation-contracts` RustcMetadata (4.952s) → `merge-poller:merge-poller` RustcMetadata (7.312s) → `core:runtime` RustcMetadata (12.950s) → `app:app` Rustc (36.165s) → `core:coordinator_inbox_live_test` Rustc (55.638s).
- Head 3: `work-db:work-db` RustcMetadata (12.331s) → `observation-contracts:observation-contracts` RustcMetadata (3.988s) → `merge-poller:merge-poller` RustcMetadata (7.481s) → `core:runtime` RustcMetadata (11.009s) → `app:app` Rustc (31.283s) → `core:coordinator_inbox_live_test` Rustc (60.820s).

## Test runtime measurements

### 1. Repeated 60-test `t01` sample

Both clean trees first built the 72 compile targets and then ran:

```sh
bazel test //tools/boss/engine/work-db:work_db_test --test_filter=tests::t01:: --runs_per_test=3 --execution_log_json_file=<sample>.execution.json
```

All 24 shard test spawns executed remotely on both trees with zero cache hits (`test.xml` wrapper spawns excluded from `TestRunner` totals):

| Tree                         | Repeat 1 | Repeat 2 | Repeat 3 | Median | Summed `TestRunner` exec / queue | Critical path |   Wall |
| ---------------------------- | -------: | -------: | -------: | -----: | -------------------------------: | ------------: | -----: |
| Baseline (`main` `e8dbac14`) |   11.41s |   11.97s |   11.16s | 11.41s |                 34.540s / 0.054s |         5.02s | 6.021s |
| Head (`f390e77b`)            |   11.66s |   11.39s |   12.06s | 11.66s |                 35.108s / 0.092s |         5.93s | 6.829s |

### 2. Full 30-target fixture-using engine test suite

All 30 non-manual Rust test targets in `//tools/boss/engine/...` that depend on `work_db_test_support`, `work-db-test-support`, `work-db-fixtures`, or `work_db_test` were queried identically on both trees:

```sh
bazel query '(tests(//tools/boss/engine/...) intersect rdeps(//tools/boss/engine/..., set(//tools/boss/engine/work-db:work_db_test_support //tools/boss/engine/work-db-test-support:work-db-test-support //tools/boss/engine/work-db-fixtures:work-db-fixtures //tools/boss/engine/work-db:work_db_test))) except attr("tags", "\bmanual\b", tests(//tools/boss/engine/...)) except kind("sh_test", tests(//tools/boss/engine/...))' --output=label
```

Each tree ran `bazel test` across those 30 targets on its clean warm tree (`74` uncached remote shard test spawns, excluding `test.xml` wrapper spawns):

| Tree                  | Executed shard spawns | Targets passed | Summed `TestRunner` exec | Summed `TestRunner` queue | `work_db_test` (8 shards) `TestRunner` exec | Critical path |     Wall |
| --------------------- | --------------------: | -------------: | -----------------------: | ------------------------: | ------------------------------------------: | ------------: | -------: |
| Baseline (`e8dbac14`) |                    74 |        30 / 30 |                1751.514s |                    0.269s |                                    292.590s |       100.17s | 101.184s |
| Head (`f390e77b`)     |                    74 |        29 / 30 |                1701.713s |                    0.504s |                                    246.732s |        96.21s |  97.212s |

Across the 30 targets, summed `TestRunner` execution was `2.84%` lower on head (`-49.801s`) and full `work_db_test` was `15.67%` lower (`-45.858s`), within normal shared-worker variance.

During the 74-shard head run, shard 8 of 12 in `//tools/boss/engine/core:engine_lib_jj_046_test` failed `merge_poller_integration_tests::merge_flow_event_bus::measure_observe_to_act_latency_before_and_after` (`after_event_bus_ms=680.45` vs. `before_sweep_only_ms=515.62`, exit 101). That test measures real wall-clock latency across external `jj` subprocesses under parallel load. On clean head (`f390e77b`), a full 12-shard rerun of `//tools/boss/engine/core:engine_lib_jj_046_test` (invocation `37c47309-5aa7-465a-85a8-f3e5577cd5e3`, `11.031s` wall) exited 0 and passed.

## Release binary size

Both clean trees built:

```sh
bazel build --config=release --compilation_mode=opt --remote_download_outputs=toplevel //tools/boss/engine/core:engine
```

- Baseline (`e8dbac14`): `120,610,720` bytes (invocation `56a5902f-dc8c-4d0f-8ba9-338df11f1e11`)
- Head (`f390e77b`): `120,513,872` bytes (invocation `1a035a49-c613-4f55-a9fb-f3e65ede6ded`)
- Change: **`-96,848` bytes (`-0.0803%`)** — optimized Darwin arm64 binary size is slightly smaller. Linux binary size was not measured locally.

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

| Measurement                   | Baseline (`e8dbac14`) invocation       | Head (`f390e77b`) invocation           |
| ----------------------------- | -------------------------------------- | -------------------------------------- |
| Compile pair 1                | `2679d2f4-844f-4dfd-8474-868d4824cc5a` | `61360c01-6f99-471c-843b-dcfac53e82c4` |
| Compile pair 2                | `60137f4c-4493-4537-9662-000f67b50b8f` | `9c77d0ef-7161-426b-9c62-da8dd84b5fe2` |
| Compile pair 3                | `ccd45301-0dd2-4d7d-9617-43a0e5c8bfac` | `e38f049d-cc02-4a7d-8ea5-4753f96c335e` |
| Repeated 60-test `t01` sample | `d1e1c424-9a35-4a7f-a578-1f9e241c9514` | `69f703fa-0ef7-4a20-9c78-e02c9f58cf1c` |
| Full 30-target fixture suite  | `93983486-3c32-43e7-bc8f-4ad053c873b3` | `c85220f5-7ee5-4229-bed7-fd3207293ca4` |
| Release `engine` binary build | `56a5902f-dc8c-4d0f-8ba9-338df11f1e11` | `1a035a49-c613-4f55-a9fb-f3e65ede6ded` |
