# Driver test shard balance after Python batching

Measured on 2026-12-22, starting at `3e08cc4bf868417d60224020f704045d5e2a769a` (PR #5365).

## Finding and change

The alphabetic, index-modulo-32 partition gives each shard 48–49 cases but concentrates expensive integration matrices on a few shards. Repeating the suite reproduces the skew. The fix is opt-in longest-processing-time placement in the existing Rust test wrapper, using measured case costs. `driver_test` still has 32 shards, one libtest thread per shard, and one test-mode compilation. No production code, test bodies, assertions, deadlines, or isolation settings change.

The checked-in [profile](../../tools/boss/engine/driver/test-shard-weights.json) contains 303 cases whose median duration was at least 0.5 seconds in the initial three runs. Costs are rounded to 100 ms. The remaining cases use their measured mean, 48 ms. These are relative placement hints, not deadlines or an inventory. Libtest still enumerates every case, including newly added cases. Removed or platform-specific names in the profile do not add cases. Cases are assigned by decreasing estimated cost, then name, to the shard with the least estimated work; case count and shard index break ties. Selection preserves enumeration order, exact matching, and existing filtering semantics. No machine name, CPU count, or random seed affects assignment. Other targets retain ordinal sharding.

## Method and limitations

Four batches were run in order: original ordinal baseline A, balanced A, ordinal control B, balanced confirmation B. Each batch executed all 32 shards three times through `bazel test`, on the same remote macOS ARM64 worker pool, with the same agent configuration and cache settings. All 384 shard actions executed successfully, with no cache hits or retries. Builds retained their ordinary action/disk/remote cache hits; no caches were disabled or invalidated. `--runs_per_test=3` requested the repetitions. The control changed only the driver's profile opt-in; its wrapper used the original ordinal partition.

This is not a like-for-like comparison against Linux Buildkite build 39887's observation of 67.754 seconds on shard index 22, with 51.066 seconds of queueing. Its separate XML action queued for 85.441 seconds and executed for 0.059 seconds. That particular slow shard does not repeat on this platform: baseline A's one-based shard 23 took 21.839 seconds at the median. Different platform inventories and shared-host contention prevent attributing the original single observation to one case. The repeated macOS measurements demonstrate the current assignment imbalance and its reduction; they do not establish an exact Linux speedup.

Both sides used libtest's JSON timing output (`RUSTC_BOOTSTRAP=1` enables its unstable runtime reporting options; it is not set for normal tests or builds). Per-case time includes each case's own fixture setup, body, and cleanup. Bazel JSON execution logs distinguish the test action, remote queue, and separate `generate-xml.sh` action. Test-action time includes wrapper/enumeration overhead. No engine was launched.

The pool's load varied. Baseline A to balanced A reduced aggregate executed work 15.3%; control B to balanced B increased it 9.3%. Neither is claimed as a total-work improvement. The maximum and spread improve in both pairs, including the pair whose after sample did more aggregate work. Queue time is reported separately and is not counted as a sharding win.

## Executed shard timings

Seconds; spread is maximum minus minimum, and standard deviation is population standard deviation. Total is summed test-action wall time, not CPU time or end-to-end Bazel time.

| Batch      | Run | Minimum | Median | Maximum | Spread | Standard deviation | Total work |
| ---------- | --: | ------: | -----: | ------: | -----: | -----------------: | ---------: |
| Ordinal A  |   1 |  10.765 | 27.605 |  49.654 | 38.889 |             10.451 |    982.640 |
| Ordinal A  |   2 |  15.805 | 28.760 |  54.145 | 38.340 |             11.526 |    991.217 |
| Ordinal A  |   3 |  13.601 | 30.223 |  52.403 | 38.802 |             10.540 |    999.268 |
| Balanced A |   1 |  14.239 | 26.873 |  35.369 | 21.130 |              5.238 |    838.585 |
| Balanced A |   2 |  17.364 | 26.907 |  35.077 | 17.713 |              4.255 |    847.106 |
| Balanced A |   3 |  16.623 | 26.703 |  35.034 | 18.411 |              4.479 |    832.372 |
| Ordinal B  |   1 |  12.065 | 22.105 |  41.696 | 29.631 |              7.233 |    779.362 |
| Ordinal B  |   2 |   8.649 | 24.779 |  41.901 | 33.252 |              7.652 |    813.870 |
| Ordinal B  |   3 |   8.786 | 23.971 |  42.774 | 33.988 |              7.935 |    790.061 |
| Balanced B |   1 |  17.608 | 28.252 |  34.870 | 17.262 |              4.668 |    900.334 |
| Balanced B |   2 |  19.671 | 26.541 |  33.676 | 14.005 |              3.949 |    849.009 |
| Balanced B |   3 |  18.515 | 27.277 |  38.476 | 19.961 |              4.763 |    854.642 |

Mean of each run's maximum: A **52.067 → 35.160 s**, down **16.907 s / 32.5%**; B **42.124 → 35.674 s**, down **6.450 s / 15.3%**. Mean spread: A **38.677 → 19.085 s** (50.7% lower); B **32.290 → 17.076 s** (47.1% lower). Balancing moves work onto formerly light shards, so the median need not decrease.

As a placement-only model, assigning the _same_ balanced-B per-case medians to both layouts gives a maximum of **47.448 s ordinal versus 31.201 s balanced**, spread **35.404 versus 10.964 s**, and identical summed work **838.484 s**. These are computed case sums, not additional executions; the measured runs above remain the performance evidence.

## Dominant cases and overhead

Initial baseline medians, in seconds; shard numbers are one-based.

| Case                                                                                                                 | Shard | Median |
| -------------------------------------------------------------------------------------------------------------------- | ----: | -----: |
| `kiro::tests::all_eighteen_capabilities_are_denied_and_restricted_worker_kinds_preserve_posture`                     |    24 | 20.194 |
| `codex::tests::git_store_guard_is_armed_through_the_trace_shim_and_refuses_store_writes`                             |    31 | 15.358 |
| `kiro::brief_admission_tests::damaged_admission_state_reports_the_hook_exception_without_prompt_text`                |    32 | 13.676 |
| `kiro::tests::real_entry_point_delivers_brief_only_after_effort_dump_and_held_check_line_and_confirms_session_start` |     5 | 12.435 |
| `kiro::approval_watch_tests::malformed_sidecar_fails_as_typed_permanent_permission_relay_error`                      |    25 | 12.423 |
| `kiro::integrity_tests::secondary_jj_workspace_accepts_tracked_nested_agents_md_and_rejects_unsnapshotted_untracked` |    15 | 10.868 |
| `grok::hooks::tests::git_store_guard_refuses_store_writes_via_grok_payload`                                          |    15 | 10.143 |
| `kiro::integrity_tests::nested_repo_tracked_agents_md_files_pass_rust_python_and_real_launcher`                      |    14 | 10.108 |

Shard 15 contains two of the dominant cases; shard 31 combines the Codex guard matrix with an 8.95-second redirection matrix and a 7.45-second Kiro relay case. Shard 24 combines the 20.19-second capability matrix with an 8.64-second startup-failure case. This is measured work concentration, not just queue delay.

A separate three-repeat filtered probe added temporary `Instant` measurements to the largest case and its fixture constructor. Fresh fixture construction took **0.028 / 0.024 / 0.044 s**, while the whole case took **10.285 / 11.230 / 12.217 s**. Most time was in the six real provisioning and permission checks: permission configuration alone took about 8.33 / 9.25 / 9.42 s across the worker kinds. The isolated case being faster than its full-suite median also demonstrates load sensitivity. The probes were removed; fixtures are still created independently and no checks were replaced with stubs.

The difference between action time and libtest suite time had per-run medians of **0.896–0.944 s** in baseline A and **0.701–0.887 s** in balanced B. That wrapper/enumeration/cleanup overhead is too small to explain the baseline 38-second spread.

| Batch      | Test queue median range across runs | Test queue maximum | XML execution median / total (96 actions) | XML queue median / maximum |
| ---------- | ----------------------------------: | -----------------: | ----------------------------------------: | -------------------------: |
| Ordinal A  |                        9.018–10.064 |             17.992 |                             0.034 / 3.918 |            13.930 / 24.283 |
| Balanced A |                         0.002–0.003 |             14.976 |                             0.027 / 2.863 |             0.008 / 10.465 |
| Ordinal B  |                         1.862–2.536 |             17.710 |                             0.025 / 2.614 |             2.620 / 11.426 |
| Balanced B |                         7.450–7.931 |             22.303 |                             0.024 / 2.512 |            22.558 / 27.412 |

Bazel recorded a few queue times of -0.001 s (timestamp precision); they are retained in the raw summaries. XML computation is negligible here; XML queueing can dominate the time after a test completes. This change does not alter remote scheduling or XML generation.

## Inventory and validation

All twelve full-suite runs executed the same **1,544 distinct names**, exactly once per run, with zero ignored or failed cases. Every shard's `passed + filtered_out` agrees with that union. The profiling reader rejects missing shards, missing cases, duplicates, ignored/failed cases, and repeated execution attempts; before/after comparison checks names, not just counts.

`bazel build //tools/boss/engine/driver:driver_test` passed. Wrapper tests exercise the actual patched template with synthetic costs, including deterministic ties, filtered subsets, new and stale entries, fewer cases than shards, malformed/missing profiles, propagation of case failures, and unchanged ordinal behavior. The inventory reader has negative tests for omitted and duplicated cases. Run them with:

```sh
bazel test //tools/test-sandbox:weighted_sharding_test //tools/test-sandbox:profile_rust_test_test //tools/test-sandbox:test_wrapper_scale_test //tools/test-sandbox:test_filter_guard_test
```

## Reproduce or refresh the cost hints

From the repository workspace, use an absolute path for an existing evidence directory in place of `/tmp/driver-profile`:

```sh
bazel test //tools/boss/engine/driver:driver_test --runs_per_test=3 --test_env=RUSTC_BOOTSTRAP=1 --test_arg=-Z --test_arg=unstable-options --test_arg=--format=json --test_arg=--report-time --execution_log_json_file=/tmp/driver-profile/execution.json --build_event_json_file=/tmp/driver-profile/bep.json
```

Copy that target's completed `bazel-testlogs` directory before running another batch. Run [profile_rust_test.py](../../tools/test-sandbox/profile_rust_test.py) with `--logs <copied-directory> --execution-log <execution.json>` for the per-run summary, all shard timings, and dominant cases. Add `--before-logs <baseline-directory>` to verify unchanged inventory, or `--write-weights <profile-path>` to regenerate the cost hints from medians. To measure an ordinal control, remove only the driver's `RUST_TEST_SHARD_WEIGHTS` opt-in and its profile data entry, then restore them for the balanced run. Keep cache settings, reporting flags, shard count, and worker class the same.

Initial baseline invocation: `eb2c665e-d96c-4b06-94be-c5196fbe4952`; balanced A: `566fe33f-257a-4d78-842a-aed4ed6c3a28`; ordinal B: `abf32245-dd1d-4c37-b781-30a81d259072`; balanced B: `5f95a798-f03f-4a77-b2fa-8d8cb98da9a9`. The cost profile was generated only from baseline A and was not retuned against either after sample.

## All shards

Median executed action seconds over each batch's three repetitions. Shard numbers are one-based; case membership changes between ordinal and balanced columns.

| Shard | Ordinal A | Balanced A | Ordinal B | Balanced B |
| ----: | --------: | ---------: | --------: | ---------: |
|     1 |    27.483 |     24.314 |    27.216 |     25.123 |
|     2 |    37.164 |     29.552 |    28.944 |     33.375 |
|     3 |    28.667 |     17.604 |    23.699 |     25.753 |
|     4 |    15.805 |     30.316 |    17.630 |     29.969 |
|     5 |    31.980 |     26.887 |    30.841 |     27.488 |
|     6 |    13.601 |     27.445 |     8.786 |     27.060 |
|     7 |    21.113 |     30.386 |    23.281 |     28.081 |
|     8 |    27.726 |     23.953 |    26.679 |     24.577 |
|     9 |    22.561 |     33.158 |    20.117 |     32.526 |
|    10 |    25.719 |     27.851 |    26.138 |     30.920 |
|    11 |    22.801 |     21.567 |    19.732 |     30.773 |
|    12 |    20.137 |     30.517 |    20.407 |     31.846 |
|    13 |    16.583 |     26.841 |    19.713 |     23.120 |
|    14 |    35.957 |     35.077 |    26.738 |     29.727 |
|    15 |    49.654 |     30.925 |    41.901 |     20.988 |
|    16 |    28.132 |     31.471 |    21.329 |     30.347 |
|    17 |    46.966 |     28.900 |    33.566 |     31.244 |
|    18 |    22.250 |     25.541 |    21.035 |     28.800 |
|    19 |    28.313 |     26.528 |    20.557 |     24.733 |
|    20 |    17.318 |     30.937 |    18.890 |     26.046 |
|    21 |    26.779 |     26.292 |    24.924 |     27.262 |
|    22 |    27.552 |     24.334 |    22.526 |     21.579 |
|    23 |    21.839 |     26.519 |    16.647 |     21.925 |
|    24 |    51.656 |     23.633 |    37.554 |     25.905 |
|    25 |    40.165 |     26.997 |    27.588 |     25.976 |
|    26 |    44.935 |     31.045 |    33.705 |     23.126 |
|    27 |    44.834 |     20.038 |    30.003 |     27.239 |
|    28 |    27.427 |     29.389 |    15.469 |     32.012 |
|    29 |    48.279 |     20.620 |    32.118 |     20.719 |
|    30 |    32.871 |     29.536 |    18.020 |     27.541 |
|    31 |    48.321 |     21.838 |    41.657 |     26.015 |
|    32 |    42.254 |     26.078 |    29.266 |     30.099 |
