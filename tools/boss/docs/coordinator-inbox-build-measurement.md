# Coordinator inbox build measurement

## Decision

Keep the change as a draft. The final round is slower overall and uses more worker action-seconds. Removing forced local compilation eliminates the inbox target’s client-side input staging, but the shared-pool samples do not establish an isolated whole-build speedup or a reduction in worker work.

The existing `no-remote-exec` tag applied to the Rust and Clippy actions as well as the host-Claude test. The test now uses the existing `twin_test` rule: `coordinator_inbox_live_binary_test` compiles with the ordinary remote toolchain, and the original `coordinator_inbox_live_test` wrapper supplies host Claude/tmux and retains its execution restrictions. The helper retains the `_test` suffix required by the existing isolated-state-root guard.

No Rust test source, assertion, timeout, or production behavior changes. The original target was already manual. The change adds a second test target, the compile-only helper `coordinator_inbox_live_binary_test`, tagged `manual` and `requires-credentials` so affected-test gates that exclude `requires-credentials` (which include manual targets otherwise) select only the `coordinator_inbox_live_test` wrapper and never the helper, which lacks host Claude/tmux and would fail if run directly. Gate query: `kind(".*_test rule", rdeps(//..., <engine_lib sources>)) except attr(tags, "requires-credentials", //...)` selects `//tools/boss/engine/core:coordinator_inbox_live_test` and not `coordinator_inbox_live_binary_test` or `coordinator_inbox_real_model_test`. CI’s `clippy_manual_targets` query selects the new manual Rust target, preserving lint coverage. All seven cases remain, including the two real-host end-to-end checks: native inbox acknowledgement and correlated terminal delivery without submitting or erasing an unsent draft. Those checks require the real Claude client and terminal; replacing them with a mock transport would lose their interoperability coverage.

**Which part of the tail dominates.** In the runs that reproduced the long tail (preliminary 2 and 3), client input download was the largest part: 38.2s of the 73.2s and 44.0s of the 48.2s final compile action. The detailed action tables below come from final pairs 4–6, where the inbox target was not the last action.

## Method

- Common base: `ed48d6b493f2a26ba71584d8f925fe40656c8b49`.
- Same macOS arm64 client and remote-execution pool, Bazel 9.3.3, normal `--config=agent` (CI stripping and pipelined compilation), and default `--remote_download_outputs=minimal`.
- Three interleaved before/after pairs on the final `_test`-suffixed target. Each sample followed a warm-up on the original source. The only measured source edit renamed the local `stmt` binding and its use in `work-db/src/query_ensure.rs::row_exists`. Before used `inbox_measure_statement_4/5/6`; after used `inbox_changed_statement_4/5/6`. Distinct equivalent renames make genuine source inputs differ while every cache stays enabled. The edits were restored after measurement.
- The queried set contains 101 baseline targets and 102 after adding the compilation helper. The same Rust/metadata/Clippy work is selected, including the helper’s Clippy action. No target or action was excluded to get a result.
- Elapsed time is monotonic process wall time. Critical path and client-local stages come from the Bazel profile. Worker action-seconds cover Rustc, RustcMetadata, and Clippy actions and sum remote `executionWallTime` plus local `subprocess.run` profile duration; these are summed parallel durations, not CPU seconds. Queue values are the raw reported remote `queueTime` sum. Negative values expose timestamp skew and are not evidence of negative waiting.
- Preliminary pairs using a helper name without the `_test` suffix are excluded from these final tables. A subsequent live test correctly rejected that name through the isolation guard; renaming the helper fixed the issue without changing the guard. All six final comparison builds exited 0.

```sh
bazel query 'tests(//tools/boss/engine/...) intersect rdeps(//tools/boss/engine/..., //tools/boss/engine/work-db:all)' --output=label
bazel build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks --profile=<sample>.profile.gz --execution_log_json_file=<sample>.execution.json -- <queried labels>
```

## Whole-build results

| Sample           | Elapsed s | Critical path s | Worker action-seconds | Reported queue s | Executed Rust/metadata/Clippy actions |
| ---------------- | --------: | --------------: | --------------------: | ---------------: | ------------------------------------: |
| inbox-baseline-4 |   152.860 |         151.680 |              1717.249 |            3.693 |                                   303 |
| inbox-head-4     |   322.419 |         320.250 |              2575.297 |           40.681 |                                   303 |
| inbox-baseline-5 |   280.999 |         279.420 |              2482.640 |            6.863 |                                   303 |
| inbox-head-5     |   379.316 |         378.020 |              2500.406 |         2784.905 |                                   303 |
| inbox-baseline-6 |   434.661 |         433.360 |              2318.845 |         3107.264 |                                   303 |
| inbox-head-6     |   661.050 |         659.750 |              3407.834 |        17043.211 |                                   303 |

| Quantity              | Before median | After median |                  Change |
| --------------------- | ------------: | -----------: | ----------------------: |
| Elapsed               |      280.999s |     379.316s |      +98.317s (+34.99%) |
| Critical path         |      279.420s |     378.020s |      +98.600s (+35.29%) |
| Worker action-seconds |     2318.845s |    2575.297s |     +256.452s (+11.06%) |
| Reported queue        |        6.863s |    2784.905s | +2778.042s (+40478.54%) |

Raw execution-log worker sums, before substituting the local monotonic subprocess durations: inbox-baseline-4=1717.248s, inbox-head-4=2575.297s, inbox-baseline-5=2482.639s, inbox-head-5=2500.406s, inbox-baseline-6=2318.844s, inbox-head-6=3407.834s. Where these disagree, the profile is used explicitly rather than treating a local duration longer than its entire action as real work.

## Inbox action breakdown

The two actions can overlap, including waiting for shared downloads; their elapsed durations must not be added to describe the build’s tail. `Client slot` is the profile’s semaphore wait, distinct from the executor-reported queue. Local action upload/result-fetch fields are not reported; their blocking input downloads are visible in the profile. Remote setup includes worker input preparation.

| Sample/action           | Action s | Local process s | Client download s | Client slot s | Remote execution s | Remote queue s | Remote setup s | Upload s | Result fetch s |
| ----------------------- | -------: | --------------: | ----------------: | ------------: | -----------------: | -------------: | -------------: | -------: | -------------: |
| inbox-baseline-4/Clippy |    3.062 |           1.155 |             1.673 |         0.000 |                  — |              — |              — |        — |              — |
| inbox-baseline-4/Rustc  |   15.888 |          10.643 |             5.093 |         0.000 |                  — |              — |              — |        — |              — |
| inbox-head-4/Clippy     |    3.527 |           0.000 |             0.000 |         0.695 |              1.576 |          0.013 |          0.745 |    1.002 |          0.000 |
| inbox-head-4/Rustc      |   11.067 |           0.000 |             0.000 |         0.000 |              7.691 |          0.009 |          2.709 |    0.420 |          0.002 |
| inbox-baseline-5/Clippy |    5.889 |           2.803 |             2.760 |         0.000 |                  — |              — |              — |        — |              — |
| inbox-baseline-5/Rustc  |   17.923 |          12.527 |             5.107 |         0.000 |                  — |              — |              — |        — |              — |
| inbox-head-5/Clippy     |   37.718 |           0.000 |             0.000 |         0.700 |              0.967 |         35.058 |          0.352 |    0.488 |          0.000 |
| inbox-head-5/Rustc      |   38.482 |           0.000 |             0.000 |         0.453 |              3.815 |         33.309 |          0.208 |    0.902 |          0.000 |
| inbox-baseline-6/Clippy |    5.975 |           1.210 |             4.555 |         0.000 |                  — |              — |              — |        — |              — |
| inbox-baseline-6/Rustc  |   12.121 |           3.548 |             8.328 |         0.000 |                  — |              — |              — |        — |              — |
| inbox-head-6/Clippy     |   34.430 |           0.000 |             0.000 |         0.000 |              2.040 |         30.904 |          1.024 |    0.116 |          0.001 |
| inbox-head-6/Rustc      |   88.072 |           0.000 |             0.000 |         0.000 |             11.389 |         68.429 |          4.940 |    0.531 |          0.000 |

## Compile, link, startup, and the cases

Separate phase-reporting builds used the same unchanged test sources with temporary target-local `-Ztime-passes` and `RUSTC_BOOTSTRAP=1` solely to expose compiler stages. These diagnostic settings are absent from the change and from every whole-build sample. They do not change optimization or disable any cache. The baseline diagnostic executed locally and the after diagnostic remotely, as intended by the scheduling change; these single samples are a phase breakdown, not a compiler-speed claim.

| Compiler phase                                     | Before s | After s |
| -------------------------------------------------- | -------: | ------: |
| Compiler outside link phase (`total - link_crate`) |    1.885 |   1.145 |
| Link phase (`link_crate`)                          |    1.845 |   0.926 |
| Linker subprocess (`run_linker`, included above)   |    1.685 |   0.806 |
| Compiler total                                     |    3.730 |   2.071 |

Compiler probe invocations: before `1f94514c-bdf0-439f-99e8-dd939da00fea`; after `e6e2f21b-7f10-468d-a511-f0cac2f1058b`. Both exited 0.

A separate temporary timing probe measured each real-client case from fixture creation to registration/composer readiness, then through delivery and assertions. It ran via `bazel test //tools/boss/engine/core:coordinator_inbox_live_test --runs_per_test=3 --test_arg=--nocapture --test_output=all`. All seven cases passed in all three before and three after runs with uncached TestRunner actions. Probe statements were removed afterwards.

| Runtime phase                            | Before samples, ms | After samples, ms |
| ---------------------------------------- | ------------------ | ----------------- |
| Headless fixture/client startup          | 291, 376, 459      | 160, 131, 154     |
| Headless inbox confirmation              | 154, 156, 155      | 153, 157, 156     |
| Headless complete case                   | 454, 540, 619      | 327, 307, 327     |
| Terminal fixture/client/composer startup | 1049, 1041, 1114   | 920, 841, 925     |
| Terminal inbox confirmation              | 168, 170, 155      | 182, 173, 161     |
| Terminal complete case                   | 1243, 1241, 1295   | 1145, 1055, 1178  |
| Whole seven-case libtest suite           | 1260, 1260, 1320   | 1190, 1120, 1220  |
| Sandboxed test action                    | 2536, 2542, 2629   | 2624, 2625, 2672  |
| Wrapper/startup/cleanup outside libtest  | 1276, 1282, 1309   | 1434, 1505, 1452  |

The build comparison does not execute tests, so fixture startup and real waiting contribute zero to those build critical paths. Runtime stays small and the end-to-end cases retain their existing deadlines and assertions.

## What finishes last

| Pair | Before last action                      | Before finish s | After last action     | After finish s | Finish change s |
| ---- | --------------------------------------- | --------------: | --------------------- | -------------: | --------------: |
| 4    | `engine/app:worker_pane_lifecycle_test` |         152.072 | `engine/app:app_test` |        321.385 |        +169.313 |
| 5    | `engine/app:app_test`                   |         280.178 | `bossctl:bossctl`     |        378.581 |         +98.402 |
| 6    | `bossctl:bossctl`                       |         433.902 | `bossctl:bossctl`     |        660.315 |        +226.412 |

Whole-engine-dependent test binaries and their CLI executable data dependencies still finish last. They already execute remotely, so moving a host-only tag to an execution wrapper does not remove their compile or dependency cost. A narrow dependency boundary would be a different optimization. Unchanged upstream actions and shared-pool conditions vary substantially between samples; the entire whole-build delta cannot be attributed to this leaf scheduling change.

## Final comparison invocations

| Sample           | Invocation                             |
| ---------------- | -------------------------------------- |
| inbox-baseline-4 | `463b47cb-ff2a-4fea-a79e-314d4a3e8433` |
| inbox-head-4     | `f34f0fd7-2393-44ee-9415-497a618f61aa` |
| inbox-baseline-5 | `493b6d48-cab3-4ffe-8ac3-1804b4ab104e` |
| inbox-head-5     | `06652c7e-4f53-445c-b701-41d7bf046d28` |
| inbox-baseline-6 | `c235f75e-983c-4c45-a1a5-9fdc9fa10c31` |
| inbox-head-6     | `3366367c-59f4-43cd-9607-e66761d35cb7` |

## Preliminary comparison (before the executable-name correction)

These three earlier pairs used the same base and equivalent edits numbered 1–3, but the after helper was named `coordinator_inbox_live_binary`. The build succeeded, then the live test exposed the missing `_test` suffix. These six compilation samples are retained here for completeness and are not the final validation set. Across both rounds there were six before and six after measured compilation builds, with an original-source warm-up before each sample.

| Sample           | Elapsed s | Critical path s | Worker action-seconds | Last action                               | Invocation                             |
| ---------------- | --------: | --------------: | --------------------: | ----------------------------------------- | -------------------------------------- |
| inbox-baseline-1 |   214.143 |         211.350 |              1643.561 | `engine/core:comments_crud_test`          | `d2c3534c-d0b3-4c64-8a2e-1f0abc9eeb5d` |
| inbox-head-1     |   210.273 |         208.890 |              1756.734 | `engine/app:proposal_questions_test`      | `2e2f1e4e-d65b-4067-97cb-2ab4c51704d3` |
| inbox-baseline-2 |   241.966 |         240.840 |              1428.209 | `engine/core:coordinator_inbox_live_test` | `6a9ea524-b974-473f-b6c0-720fc6686568` |
| inbox-head-2     |   129.033 |         127.800 |              1585.154 | `engine/app:app_test`                     | `68b9f96e-e559-4a41-a3ea-0e501a7d5320` |
| inbox-baseline-3 |   155.795 |         154.460 |              1501.663 | `engine/core:coordinator_inbox_live_test` | `34a8c1e1-446c-40a0-9019-f50fb65ab0f9` |
| inbox-head-3     |   133.223 |         131.540 |              1529.004 | `engine/core:control_verbs_test`          | `55fd148c-1016-4f7e-93a8-c21dbabc49c3` |

The inbox target was last on preliminary baseline runs 2 and 3: 73.198s and 48.182s for its final compile action. Their input staging alone took 38.249s and 44.019s. This reproduces the old critical tail on the current base, but not on every build. Preliminary run 2 reported 651.125s local compiler execution inside a 73.198s action; its monotonic subprocess span was 27.122s. Preliminary run 3 similarly reported 260.075s inside a 48.182s action, versus a 3.541s subprocess span. The worker totals above use the monotonic local spans, and the inconsistent raw log values are not treated as real execution time.
