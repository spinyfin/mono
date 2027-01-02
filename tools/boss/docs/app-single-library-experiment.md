# App single-library experiment

This report covers the app-only conversion that made `app:app_test_support` a test-only alias of the production app library ([mono#5902](https://github.com/spinyfin/mono/pull/5902)). Runtime consolidation remains a separate capability.

The merge-commit remeasurement below is the elapsed-time check for that conversion. Both edits are still not distinguishable from noise: app-library compile work and median worker execution fell, but elapsed time did not meet the pre-registered speedup rule. The in-PR cohort of twelve builds is kept as a prior record.

## Merge-commit remeasurement

Verdict: still not distinguishable from noise for both edits — app-edit differences between tree medians were −51.769 s (−14.32%) for worker execution and −0.511 s (−0.85%) for elapsed; shared-edit differences between tree medians were −69.252 s (−13.98%) for worker execution and −2.031 s (−2.18%) for elapsed. Across matched pairs, the median paired differences were −1.737 s elapsed / −46.546 s worker (app) and +12.663 s elapsed / −64.115 s worker (shared); the typical matched shared-edit pair was therefore slower on the candidate. App library/metadata/Clippy execution fell in all twelve pairs (medians −51.03% and −52.18%). Worker execution fell in five of six pairs for each edit. Elapsed time was lower on the candidate in only three app pairs and two shared pairs, so the speedup rule is unmet. Summed queue was under 1 s in twenty-one of twenty-four builds, so waiting for workers does not explain the elapsed mix. Elapsed-delta IQR (exclusive `(n+1)p` quartiles) was 42.982 s (app) and 51.398 s (shared). Beyond the observed results, meeting the elapsed median and majority clauses on this sample would have required an additional uniform candidate-elapsed reduction of just over 9.621 s for app edits and just over 35.433 s for shared edits. Added after sampling as a spread-based resolution check: centring each edit's paired elapsed differences on their median and applying the 5-of-6 clause alone requires a shift of just over 11.358 s (app) and just over 22.771 s (shared).

Compare two fixed trees and no later default-branch changes:

- **Baseline:** `8230b470991ef06c9114278b325ef11df4990858`, the parent of the merge.
- **Candidate:** `1a398c1cb5c949f58cd3511e1b83ad15d55e73b5`, the merge of #5902.

The method is the earlier one: the same two source edits, the same build command and settings, one client machine, and one Darwin arm64 worker class. Each tree is warmed before the numbered edit. The same numbered edit is applied to both trees in a pair. Six matched pairs per edit, 24 measured builds, one build at a time. App-edit order starts on the baseline (`B H H B B H H B B H H B`). Shared-edit order starts on the candidate (`H B B H H B B H H B B H`) so load changes do not favour one side. Slow builds stay in the tables. An infrastructure failure is listed and the whole pair is repeated; only the successful repeat enters the statistics. Caches stay on. No build-priority, worker-setting, or artificial-load changes.

### Pass rule (registered before sampling)

Apply independently to each edit. Pair _i_ uses the same numbered source edit on both trees.

**Metrics.** Elapsed time and critical path come from Bazel's completed-command summary. Worker execution is the sum of `executionWallTime` over executed (non-cached) actions. Summed queue is the sum of `queueTime` over those actions. Summed parallel queue or worker time can exceed elapsed time.

**Queue attribution.** For pair _i_, let Δe be candidate elapsed minus baseline elapsed and Δq be candidate summed queue minus baseline summed queue. The elapsed change is _queue-explained_ when Δe and Δq have the same sign (zero matches either sign) and |Δq| ≥ |Δe|. The queue-accounted portion of Δe is then Δe itself. When the signs match and |Δq| < |Δe|, the queue-accounted portion is sign(Δe) × |Δq| and the residual is Δe minus that portion. Opposite signs: the queue-accounted portion is 0 and the residual is Δe. Queue-accounted seconds are how much of that pair's elapsed difference waiting for workers can cover; they are not subtracted from the elapsed column.

**Repeatable speedup** when all of:

1. Median candidate worker execution is lower than median baseline worker execution.
2. Worker execution is lower on the candidate in at least five of six pairs.
3. Median candidate elapsed is lower than median baseline elapsed.
4. Elapsed is lower on the candidate in at least five of six pairs.

**Penalty** when either:

1. Median candidate worker execution is higher than median baseline worker execution and worker execution is higher on the candidate in at least five of six pairs; or
2. Median candidate elapsed is higher than median baseline elapsed, elapsed is higher on the candidate in at least five of six pairs, and at least two of those elapsed increases are not queue-explained.

**No penalty** when the result is neither a repeatable speedup nor a penalty, median candidate worker execution is at most the baseline median, worker execution is higher on the candidate in at most two pairs, and every positive elapsed delta is queue-explained (or there is none).

**Still not distinguishable from noise** for any other outcome. Then report every paired elapsed and worker-execution difference, their medians, the interquartile range of the elapsed differences, and the smallest uniform candidate-elapsed reduction that would have produced a repeatable speedup on this sample (the minimum X > 0 such that subtracting X from every candidate elapsed would satisfy the elapsed median and majority clauses, given the observed worker-execution results). If worker execution itself fails the speedup clauses, say that elapsed movement alone could not have produced a repeatable speedup.

A penalty names the build steps that cause it. This pull request does not revert the conversion.

### Results

The pass rule above was written before any timed build of this cohort. All twenty-four measured commands and all twenty-four warm-ups exited 0. No infrastructure failures. Cached Rust/metadata/Clippy spawns in the measured logs: 0. App edits executed 40 versus 37 Rust/metadata/Clippy actions, removing the `app:app_test_support` library, metadata, and Clippy actions. Shared edits executed 70 versus 69. Times below are seconds.

**App edit.** Repeatable speedup: no (elapsed lower in 3 of 6 pairs). Penalty: no. No penalty: no (three elapsed increases are not queue-explained under the registered heuristic). **Still not distinguishable from noise.** Median worker execution 361.409 → 309.639 (difference between tree medians −51.769 s). Median elapsed 60.292 → 59.781 (difference between tree medians −0.511 s). Median paired differences: elapsed −1.737 s, worker execution −46.546 s. Worker execution was lower on the candidate in 5 of 6 pairs; elapsed was lower in 3 of 6. Paired elapsed range: −60.484 to +60.744 s. Using the exclusive `(n+1)p` quartile method (`statistics.quantiles(method="exclusive")`), elapsed-delta IQR was 42.982 s and worker-delta IQR was 83.362 s (linear interpolation gives 14.246 s and 33.987 s). Worker execution already meets the speedup clauses. Beyond the observed results, the smallest additional uniform candidate-elapsed reduction that would have met the elapsed median and majority clauses is just over 9.621 s, the app/6 elapsed regression (this is the extra reduction beyond observed deltas, not the sample's resolution). Added after sampling, the smallest effect this sample could have detected given its spread — by centring the paired elapsed differences on their median (−1.7365 s exact) and applying the 5-of-6 clause alone — is a shift of just over 11.358 s.

**Shared edit.** Repeatable speedup: no (elapsed lower in 2 of 6 pairs). Penalty: no. No penalty: no (four elapsed increases are not queue-explained under the registered heuristic). **Still not distinguishable from noise.** Median worker execution 495.534 → 426.281 (difference between tree medians −69.252 s). Median elapsed 93.227 → 91.196 (difference between tree medians −2.031 s). Median paired differences: elapsed +12.663 s, worker execution −64.115 s. Worker execution was lower on the candidate in 5 of 6 pairs; elapsed was lower in 2 of 6. Paired elapsed range: −41.934 to +54.411 s. Using the exclusive `(n+1)p` quartile method (`statistics.quantiles(method="exclusive")`), elapsed-delta IQR was 51.398 s and worker-delta IQR was 68.064 s (linear interpolation gives 31.399 s and 28.118 s). Worker execution already meets the speedup clauses. Beyond the observed results, the smallest additional uniform candidate-elapsed reduction that would have met the elapsed median and majority clauses is just over 35.433 s, the shared/4 elapsed regression (this is the extra reduction beyond observed deltas, not the sample's resolution). Added after sampling, the smallest effect this sample could have detected given its spread — by centring the paired elapsed differences on their median (+12.6625 s exact) and applying the 5-of-6 clause alone — is a shift of just over 22.771 s.

| Edit   | Metric                         | Baseline median | Candidate median |            Change |
| ------ | ------------------------------ | --------------: | ---------------: | ----------------: |
| app    | Bazel elapsed                  |          60.292 |           59.781 |   -0.511 (-0.85%) |
| app    | Critical path                  |          59.745 |           59.360 |   -0.385 (-0.64%) |
| app    | Worker execution               |         361.409 |          309.639 | -51.769 (-14.32%) |
| app    | Summed queue                   |           0.275 |            0.223 |  -0.053 (-19.09%) |
| app    | App library + Clippy execution |         147.675 |           72.310 | -75.364 (-51.03%) |
| shared | Bazel elapsed                  |          93.227 |           91.196 |   -2.031 (-2.18%) |
| shared | Critical path                  |          92.785 |           90.795 |   -1.990 (-2.14%) |
| shared | Worker execution               |         495.534 |          426.281 | -69.252 (-13.98%) |
| shared | Summed queue                   |           0.399 |            0.482 |  +0.083 (+20.80%) |
| shared | App library + Clippy execution |         144.161 |           68.936 | -75.225 (-52.18%) |

#### Every measured build

| Sample        | Rust/metadata/Clippy actions | Elapsed | Critical path | Worker execution | Summed queue | App library + Clippy |
| ------------- | ---------------------------: | ------: | ------------: | ---------------: | -----------: | -------------------: |
| app-base-1    |                           40 | 201.494 |       200.640 |          449.107 |       73.201 |              165.677 |
| app-head-1    |                           37 | 141.010 |       140.400 |          345.219 |        0.385 |               98.860 |
| app-base-2    |                           40 |  74.581 |        73.930 |          361.713 |        0.359 |              131.975 |
| app-head-2    |                           37 | 135.325 |       135.020 |          472.238 |       10.721 |              107.235 |
| app-base-3    |                           40 |  67.206 |        66.930 |          371.146 |        0.254 |              160.944 |
| app-head-3    |                           37 |  59.927 |        59.380 |          316.144 |        0.243 |               68.328 |
| app-base-4    |                           40 |  53.378 |        52.560 |          361.104 |        0.268 |              155.668 |
| app-head-4    |                           37 |  54.784 |        54.440 |          296.094 |        0.163 |               73.814 |
| app-base-5    |                           40 |  52.527 |        52.020 |          328.467 |        0.205 |              132.422 |
| app-head-5    |                           37 |  47.648 |        47.050 |          303.135 |        0.202 |               70.807 |
| app-base-6    |                           40 |  50.013 |        49.230 |          340.408 |        0.282 |              139.681 |
| app-head-6    |                           37 |  59.634 |        59.340 |          302.318 |        0.159 |               63.320 |
| shared-base-1 |                           70 |  99.516 |        98.940 |          515.049 |        0.398 |              164.182 |
| shared-head-1 |                           69 | 153.927 |       153.150 |          442.418 |        0.464 |               71.894 |
| shared-base-2 |                           70 |  78.036 |        77.650 |          464.672 |        0.453 |              132.302 |
| shared-head-2 |                           69 |  82.522 |        81.760 |          409.073 |        0.491 |               65.953 |
| shared-base-3 |                           70 |  75.596 |        74.870 |          435.528 |        0.400 |              128.448 |
| shared-head-3 |                           69 |  96.435 |        96.120 |          441.739 |        0.559 |               68.805 |
| shared-base-4 |                           70 | 106.265 |       104.870 |          587.629 |        1.338 |              166.817 |
| shared-head-4 |                           69 | 141.698 |       141.050 |          417.021 |        0.544 |               58.942 |
| shared-base-5 |                           70 | 119.947 |       119.330 |          506.257 |        0.341 |              153.421 |
| shared-head-5 |                           69 |  78.013 |        77.680 |          421.098 |        0.473 |               69.067 |
| shared-base-6 |                           70 |  86.939 |        86.630 |          484.811 |        0.330 |              134.902 |
| shared-head-6 |                           69 |  85.957 |        85.470 |          431.465 |        0.323 |               70.364 |

#### Paired changes

The queue-accounted and residual columns below implement the **registered queue heuristic** (difference of summed parallel `queueTime`, clipped to Δe). Because summed queue includes overlapping and off-critical-path waits, these columns are not a measured contribution of waiting to elapsed time or a strict bound on it.

| Edit/pair | Elapsed change | Queue heuristic (clipped Δq) | Residual (heuristic) | Worker-execution change | App library + Clippy change |
| --------- | -------------: | ---------------------------: | -------------------: | ----------------------: | --------------------------: |
| app/1     |        -60.484 |                      -60.484 |                0.000 |                -103.888 |                     -66.817 |
| app/2     |        +60.744 |                      +10.362 |              +50.382 |                +110.525 |                     -24.740 |
| app/3     |         -7.279 |                       -0.011 |               -7.268 |                 -55.002 |                     -92.616 |
| app/4     |         +1.406 |                        0.000 |               +1.406 |                 -65.010 |                     -81.854 |
| app/5     |         -4.879 |                       -0.003 |               -4.876 |                 -25.332 |                     -61.615 |
| app/6     |         +9.621 |                        0.000 |               +9.621 |                 -38.090 |                     -76.361 |
| shared/1  |        +54.411 |                       +0.066 |              +54.345 |                 -72.631 |                     -92.288 |
| shared/2  |         +4.486 |                       +0.038 |               +4.448 |                 -55.599 |                     -66.349 |
| shared/3  |        +20.839 |                       +0.159 |              +20.680 |                  +6.211 |                     -59.643 |
| shared/4  |        +35.433 |                        0.000 |              +35.433 |                -170.608 |                    -107.875 |
| shared/5  |        -41.934 |                        0.000 |              -41.934 |                 -85.159 |                     -84.354 |
| shared/6  |         -0.982 |                       -0.007 |               -0.975 |                 -53.346 |                     -64.538 |

Under the registered heuristic, app/1 is the only pair flagged as fully queue-explained (baseline summed queue 73.201 s). Matching each critical-path component in the recorded Bazel profiles to its execution-log `queueTime` shows much smaller critical-path waiting:

- **app/1:** `app-base-1` critical-path `queueTime` was 9.847 s (9.798 s on `//tools/boss/engine/core:engine_lib` `RustcMetadata`); `app-head-1` was 0.019 s (difference −9.828 s). Most of the remaining critical-path difference on `app-base-1` was `processOutputsTime` (112.833 s vs 65.150 s on `app-head-1`) alongside `executionWallTime` (68.866 s vs 46.587 s).
- **app/2:** `app-base-2` critical-path `queueTime` was 0.027 s; `app-head-2` was 0.429 s (difference +0.402 s). The larger queues on `app-head-2` (`app_test` Clippy 4.626 s, `app_test` Rustc 3.202 s, `app` Clippy 2.140 s) were off the critical path. Critical-path `processOutputsTime` was 26.005 s vs 47.994 s and `executionWallTime` was 44.839 s vs 73.417 s.

Shared elapsed increases are residual under the heuristic; summed queue on both trees stayed under 1.4 s.

#### Invocation records

| Sample        | Bazel invocation                       |
| ------------- | -------------------------------------- |
| app-base-1    | `d61a890c-52c8-4da2-b73a-7914e194f929` |
| app-head-1    | `1eee09ee-0685-478b-8a69-9d2673fdc70f` |
| app-base-2    | `81111502-0393-439f-a6b3-8d7778e1795d` |
| app-head-2    | `7de6ddae-4a55-425e-8310-620d4c3a99d7` |
| app-base-3    | `217a1dd7-d6c2-4753-a6fa-2f0fa574579f` |
| app-head-3    | `095dcff3-2a81-41ff-a0b8-d27158cf05e8` |
| app-base-4    | `8b1afd26-608b-4ad7-a537-6fab3707761d` |
| app-head-4    | `11987f0b-64e7-4f8d-9159-87bd7d4ba294` |
| app-base-5    | `975fde75-d4b1-4e22-8106-d84580826e00` |
| app-head-5    | `4f96e2b0-c28f-4841-8862-83349305423a` |
| app-base-6    | `4b2d178c-8a06-4d5d-978c-e0983a769724` |
| app-head-6    | `2b3cac93-bd9b-4833-892a-30b274b24fa3` |
| shared-base-1 | `b6f0b606-b4fc-4067-9854-506c00a7ff2b` |
| shared-head-1 | `9dbbccac-696b-49c6-9e4e-c92d12ccea77` |
| shared-base-2 | `fdf2a680-0a8b-46bf-8a9a-7677e2865317` |
| shared-head-2 | `c103e565-226f-4175-be59-e7cb18e540ab` |
| shared-base-3 | `ea4b9f43-aff8-472b-96f4-69fa207dde24` |
| shared-head-3 | `2b680a13-aeb8-45c6-891d-965236ef3c2e` |
| shared-base-4 | `b61274a3-c61a-46a3-88c5-c4d359b4733d` |
| shared-head-4 | `f5656529-df09-4860-a72f-b0a800090bb1` |
| shared-base-5 | `a7637228-e480-46e6-9a71-9007303d0bd5` |
| shared-head-5 | `e11e03d9-76ea-4516-9d9a-72211f806b82` |
| shared-base-6 | `5e1f0f6b-2e70-436d-97a7-5fb6df84e80e` |
| shared-head-6 | `e985f852-c497-4747-9e5b-0b7fad93afea` |

## Prior in-PR cohort

Verdict: unproven — app-edit median worker execution fell 21.087 s (3.89%) and elapsed fell 102.891 s (27.23%); shared-edit median worker execution fell 138.371 s (13.35%) and elapsed fell 252.463 s (40.21%), but elapsed regressions in three of six matched pairs prevent claiming a repeatable speedup or no elapsed penalty.

The repo owner merged this conversion with the elapsed-time criterion unmet. Three repetitions of each of two real source edits produced twelve measured builds on one frozen base and the same remote worker pool. App library/metadata/Clippy execution fell in all six matched pairs: its median fell 105.275 s (54.53%) for app edits and 103.246 s (33.63%) for shared edits. Total worker execution fell in five pairs. The broad queue variation makes the attractive elapsed-time medians insufficient evidence of a production latency improvement. No CI speedup is asserted from that cohort.

For every app-edit pair, the affected Rust/metadata/Clippy action count fell from 38 to 35. The only removed actions were the `app:app_test_support` library, metadata, and Clippy actions. For shared edits, the count fell from 68 to 67: removing those same three actions adds two small `app-test-fakes:legacy_service_fakes` compilation actions to preserve the in-crate unit-test graph. The tables report measured execution costs, including those helper costs.

This is the app-only conversion. Runtime consolidation remains a separate capability with its own helper isolation and measurements.

### Results

All twelve measured commands exited 0. Times below are seconds.

| Edit   | Metric                         | Baseline median | Candidate median |              Change |
| ------ | ------------------------------ | --------------: | ---------------: | ------------------: |
| app    | Bazel elapsed                  |         377.820 |          274.929 |  -102.891 (-27.23%) |
| app    | Critical path                  |         377.150 |          274.290 |  -102.860 (-27.27%) |
| app    | Worker execution               |         542.042 |          520.955 |    -21.087 (-3.89%) |
| app    | Summed queue                   |        2323.772 |          745.766 | -1578.006 (-67.91%) |
| app    | App library + Clippy execution |         193.069 |           87.794 |  -105.275 (-54.53%) |
| shared | Bazel elapsed                  |         627.928 |          375.465 |  -252.463 (-40.21%) |
| shared | Critical path                  |         627.210 |          374.860 |  -252.350 (-40.23%) |
| shared | Worker execution               |        1036.730 |          898.359 |  -138.371 (-13.35%) |
| shared | Summed queue                   |        2138.850 |          527.029 | -1611.821 (-75.36%) |
| shared | App library + Clippy execution |         307.022 |          203.776 |  -103.246 (-33.63%) |

### Every measured build

| Sample        | Rust/metadata/Clippy actions |  Elapsed | Critical path | Worker execution | Summed queue | App library + Clippy |
| ------------- | ---------------------------: | -------: | ------------: | ---------------: | -----------: | -------------------: |
| app-base-1    |                           38 |  474.496 |       473.480 |          455.938 |     2921.911 |              193.069 |
| app-head-1    |                           35 |  510.130 |       509.340 |          594.692 |     3028.692 |               87.794 |
| app-base-2    |                           38 |  139.817 |       139.030 |          547.502 |        0.433 |              224.785 |
| app-head-2    |                           35 |  274.929 |       274.290 |          520.955 |      745.766 |              146.297 |
| app-base-3    |                           38 |  377.820 |       377.150 |          542.042 |     2323.772 |              174.754 |
| app-head-3    |                           35 |   75.361 |        72.870 |          411.896 |        0.575 |               87.410 |
| shared-base-1 |                           68 | 1651.417 |      1650.690 |          963.344 |    14059.613 |              324.314 |
| shared-head-1 |                           67 |  270.504 |       269.960 |          898.359 |       41.508 |              203.776 |
| shared-base-2 |                           68 |  273.793 |       273.270 |         1044.780 |      653.242 |              307.022 |
| shared-head-2 |                           67 |  714.076 |       712.350 |          798.636 |     3922.926 |              152.076 |
| shared-base-3 |                           68 |  627.928 |       627.210 |         1036.730 |     2138.850 |              299.328 |
| shared-head-3 |                           67 |  375.465 |       374.860 |         1013.900 |      527.029 |              246.565 |

### Paired changes

| Edit/pair | Elapsed change | Worker-execution change | App library + Clippy change |
| --------- | -------------: | ----------------------: | --------------------------: |
| app/1     |        +35.634 |                +138.754 |                    -105.275 |
| app/2     |       +135.112 |                 -26.547 |                     -78.488 |
| app/3     |       -302.459 |                -130.146 |                     -87.344 |
| shared/1  |      -1380.913 |                 -64.985 |                    -120.538 |
| shared/2  |       +440.283 |                -246.144 |                    -154.946 |
| shared/3  |       -252.463 |                 -22.830 |                     -52.763 |

### Invocation records

| Sample        | Bazel invocation                       |
| ------------- | -------------------------------------- |
| app-base-1    | `f5cbab0d-2730-42b4-b4ee-ec8160196282` |
| app-base-2    | `96725eba-d117-4725-898f-c5c3e0452015` |
| app-base-3    | `179a02ac-57fb-4fb3-9542-014ccfa1da20` |
| app-head-1    | `9a05e498-7843-45e6-8db0-4673bde1bcb5` |
| app-head-2    | `122c94e3-c5a4-4245-920d-be3a03bfcc37` |
| app-head-3    | `7a16066e-490d-410f-a78c-50cc5486a37e` |
| shared-base-1 | `a6d68f3f-b8bc-4e88-9b4d-c9e61294ff8e` |
| shared-base-2 | `761970a9-74d8-4319-83c4-d54ad278cd33` |
| shared-base-3 | `6e5ed854-4eef-4b55-95e6-284c7dbf0afa` |
| shared-head-1 | `f0cb389f-64ff-4cd9-b0d0-563c40532bc0` |
| shared-head-2 | `9971c3bb-a11d-45c1-9646-98e6264786f6` |
| shared-head-3 | `1800c0fb-82ba-44c4-b281-5c58ec72ffd5` |

Cached Rust/metadata/Clippy spawns in these affected-action logs: 0. Unchanged actions continue to use the action, disk, and remote caches.

## Remaining variant opportunities

Ranked by median executed Rust, metadata, and Clippy seconds across the three candidate shared-edit runs. These are gross per-edit work opportunities before replacement-helper costs, not measured elapsed-time savings or a ranking of variants untouched by this edit.

| Variant                                                                    | Median worker-seconds | Samples                |
| -------------------------------------------------------------------------- | --------------------: | ---------------------- |
| `//tools/boss/engine/core:runtime_test_support`                            |                59.137 | 59.137, 71.501, 54.643 |
| `//tools/boss/engine/completion:completion_test_support`                   |                32.094 | 25.487, 34.923, 32.094 |
| `//tools/boss/engine/live-status-runtime:live_status_runtime_test_support` |                 5.581 | 8.384, 5.581, 3.275    |
| `//tools/boss/engine/live-worker-state:live_worker_state_test_support`     |                 4.740 | 4.740, 7.152, 3.514    |

## Measurement method

Both cohorts use one workspace/client and the same configured Darwin arm64 remote-execution pool, Bazel 9.3.3, fastbuild, the inherited `agent` configuration (`ci-strip` and pipelined Rust compilation), and the repository's `remote_download_outputs=minimal` default.

The merge-commit remeasurement uses baseline `8230b470991ef06c9114278b325ef11df4990858` and candidate `1a398c1cb5c949f58cd3511e1b83ad15d55e73b5`. The prior in-PR cohort used base `1fbbab1b8f66a08c947679cd70b3b07384abbd74` and conversion snapshot `7fb65849477ceebe7ba015bb97512b066fdd8c90`. Other changes landing on the default branch are excluded from each comparison.

Each sample first restores its recorded tree and warms the same target set. It then applies a small, behavior-preserving source edit and repeats the build with separate profile and execution-log paths. Warm-up results are excluded from the measurement tables. Action, disk, and remote caches remain enabled throughout. No cache flags, build priorities, or artificial load are changed.

The edit cases are:

- **App edit:** rename the local `registry` identifier within `app/src/metrics_init.rs::init_all` to `startup_registry_sample_N`.
- **Shared edit:** rename the local `guard` identifier within `live-worker-state/src/lib.rs::is_run_live` to `live_states_sample_N`.

The same numbered rename is applied to both trees in each pair. The shared file differs between the two trees, so the paired source actions have their own inputs. The prior cohort used N = 1..3 and order `base1, head1, head2, base2, base3, head3` then `head1, base1, base2, head2, head3, base3`. The merge-commit remeasurement uses N = 1..6 and the alternating orders in the remeasurement section. The temporary edits are restored before publication.

Every warm-up and measured build uses this target set and options; only the output paths change:

```sh
bazel build //tools/boss/engine/app:all \
  //tools/boss/engine/service-fixture-adapters:all \
  //tools/boss/engine/completion-service-fixtures:all \
  --show_progress --show_progress_rate_limit=30 \
  --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect \
  --output_groups=+clippy_checks \
  --profile="$RESULTS/app-base-1.profile.gz" \
  --execution_log_json_file="$RESULTS/app-base-1.execution.json"
```

`RESULTS` is an absolute output directory. The command builds the app libraries, unit/external test binaries, and fixture targets, including Clippy. Behavior-test execution is recorded separately.

Elapsed time and critical path come from Bazel's completed-command summary. Worker-seconds sum `executionWallTime` for executed actions; queue-seconds sum `queueTime`. Cached spawns are excluded using the existing `tools/rustc-profile/action_times.py` reader. Rust library, metadata, and Clippy work is identified by the `Rustc`, `RustcMetadata`, and `Clippy` mnemonics. Summed parallel queue or worker time can exceed elapsed time. Unchanged actions still reuse caches; zero cached compilation spawns in an affected sample does not mean the whole graph was uncached.

The shared workers are not pinned or isolated. Queue delay, worker contention, and output handling therefore vary between runs. These current macOS measurements are kept separate from the older Linux CI cohort and the intervening optimizations described in [the app compile-cost investigation](investigations/engine-app-compile-cost-2026-12-28.md).

## Variant audit and resulting graph

The baseline is `1fbbab1b8f66a08c947679cd70b3b07384abbd74`. Earlier fixture extractions and guarded app access are already present on that base. This conversion follows the test-only alias approach in [the work-db experiment](work-db-single-library-experiment.md) and [mono#5350](https://github.com/spinyfin/mono/pull/5350).

Before this change, `app:app_test_support` compiled `app/src/lib.rs` again with `test-support`, substituted service dependencies, and `core:runtime_test_support`. No app source feature gates remained: the significant difference was the runtime/service type identities and feature propagation. Its direct consumers were `app-fixtures` and `phone_merge_test`. Through the facade, the external suites were `board_dispatch`, `coordinator_conversation`, `frontend_session`, `policy_rpc`, `probe_progress`, `proposal_lifecycle`, `proposal_questions`, `review_service_rpc`, and `worker_pane_lifecycle`.

The duplicate `app_test_support` library is gone: `app-fixtures` and `phone_merge_test` depend on `app` directly. All ten external suites use the production app and service identities. `app-fixtures`, `service-fixture-adapters`, and `completion-service-fixtures` own the small compatibility surfaces and shared recipes. The production app keeps its existing `APP_DEPS`. `ServerState` remains private. The in-crate `app_test` binary still compiles under `cfg(test)`; its small `app-test-fakes:legacy_service_fakes` specialization preserves the old unit-test dependency identities. This removes a duplicate library build, not the necessary unit-test binary build.

`core:runtime_test_support` remains a second compile of `core/src/lib.rs`, with a separate crate name, `test-support`, `CORE_TEST_SWAPS`, and `tempfile`. Its extra surface includes fixture construction, conflict injection, audit locking, board observations, hook envelopes, and recapture helpers. On the baseline, direct consumers included the fixture app library, `app_test`, all ten external app suites, `app-fixtures`, `engine-test-support`, the eight core suites (`completion_merge`, `conflict_reconciliation`, `coordinator_admission`, `coordinator_launch`, `coordinator_recovery`, `run_cost_persistence`, `storage_lifecycle`, `storage_review`), and `spoke-adapter:integration_test`.

After conversion, the external app suites use production runtime types through `service-fixture-adapters`. The runtime variant remains for the in-crate app test, core suites, `engine-test-support`, and spoke integration. Neutral helper re-exports from `engine-test-support` also retain a transitive runtime-variant dependency. Runtime consolidation is the separately recorded remainder of the app-only conversion; no other large library variant is consolidated here.

## Public fixture operations and access enforcement

The app's opaque `test_api` and guarded service-control handles were established before this conversion. The additional operations below must cross crate boundaries to let the existing tests inspect or control the same production objects. They are hidden fixture operations; their implementations retain the existing behavior.

| Provider                           | Newly reachable operation or value                                                                                                                                                            |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Runtime audit                      | `__fixture_lock_audit_globals_for_tests`                                                                                                                                                      |
| Runtime board invalidation metrics | `__fixture_pushes`, `__fixture_full_assemblies`, `__fixture_runtime_patches`                                                                                                                  |
| Frontend metrics                   | `__fixture_test_registry`                                                                                                                                                                     |
| Session queue                      | `__fixture_next`, `__fixture_backdate_oldest_bulk_entry`                                                                                                                                      |
| Runtime run-cost capture           | `__fixture_drain_delayed_recapture`                                                                                                                                                           |
| Dispatch coordinator               | `__fixture_inflight_dispatches`, `__fixture_recover_execution_bookmark_for_test`                                                                                                              |
| Execution worker pool              | `__fixture_idle_count`, including idle overflow slots, `__fixture_claim_working`                                                                                                              |
| Live-worker registry               | `__fixture_set_persist_boundary`, `__fixture_update_shell_pid`                                                                                                                                |
| Completion handler                 | `__fixture_with_collaborators`, `__fixture_with_publisher`                                                                                                                                    |
| Completion source collector        | `__fixture_fixture`                                                                                                                                                                           |
| Completion guide-wait observations | `__fixture_set_review_guide_wait_clock`, `__fixture_enable_review_guide_wait_observations`, `__fixture_review_guide_wait_observations`, and the hidden `ReviewGuideWaitObservation` re-export |

The convenience APIs live in `testonly` crates with package-specific Bazel visibility. Ordinary shipped targets cannot depend on them. The existing fixture boundary test now recognizes every `__fixture_*` identifier and scans the production dependency sources using the existing `attention_sources` collector. It rejects shipped references to the guarded operations and app fixture handles, including calls, imports, aliases, and re-exports outside the approved fixture implementation and test contexts. Provider allowances cover accessor definitions and bodies; ordinary functions in the same provider files are still checked. Regression cases exercise that distinction and retain the marker-based declaration rules from the prerequisite.

This is enforcement by the Bazel graph and repository boundary test. Rust visibility alone does not restrict the hidden cross-crate methods to tests. The diagnostic record is public to describe the guarded observation accessor’s return value; the record itself exposes no mutation or fixture setup. No private server fields are exposed. Default control state preserves production behavior; fixture clocks, observation buffers, and the once-only persistence signal remain unset until explicitly supplied by a fixture.

Existing shared recipes supply completion harnesses, successful cube/runner doubles, merge-poller helpers, and parameterized execution-contract stubs. Compatibility wrappers preserve queue delivery acknowledgements, hook-envelope types, idle overflow accounting, recapture drainage, and dispatch fault semantics. Board invalidation metric readers, frontend registry construction, session queue drain/backdate operations, and worker-pool claim/idle helpers have one implementation in their owning crates; the service-fixture adapters call those always-compiled `__fixture_*` definitions rather than keeping parallel bodies. No production source is copied or compiled through cross-package source labels. No existing test assertion or native shard count is removed.

## Local validation

Merge-commit remeasurement:

- All twenty-four measured `bazel build` invocations in the table exited 0 with the Rust Clippy aspect enabled. Each preceding warm-up also exited 0; warm-ups are excluded from the statistics. No pair was repeated for infrastructure failure.
- After the final measurement, the restored source tree had an empty diff against the pass-rule commit. Neither source-edit sample identifier remained in the two edited functions.

Prior in-PR cohort:

- All twelve measured `bazel build` invocations in the table exited 0 with the Rust Clippy aspect enabled. Their identical target set includes the app library, the in-crate test binary, all ten external app behavior suites, and the two fixture packages. Each preceding warm-up also exited 0; warm-ups are excluded from the statistics.
- `bazel test //tools/boss/engine/app:fixture_boundaries_test //tools/boss/engine/app:production_fixture_controls_test //tools/boss/engine/service-fixture-adapters:all //tools/boss/engine/completion-service-fixtures:all --show_progress --show_progress_rate_limit=30` exited 0 with all five test targets passing, using cached results after their individual development runs. Invocation: `55007d8c-c5cf-4322-a89c-f28a3369a0fd`. Coverage includes production fixture controls, idle overflow counting, deterministic recapture drainage, and rejection of fixture access from ordinary production functions.
- The focused boundary test exited 0 (`89f08fee-bb1e-4687-97af-44d6eea8c757`).
- The hermetic Cargo workspace update and `bazel mod deps --lockfile_mode=update` both exited 0. `MODULE.bazel.lock` remained unchanged.
- After the final measurement, the restored source tree had an empty diff against the recorded conversion snapshot. Neither source-edit sample identifier remained in the two edited functions.

No test assertions, fixture fault points, test targets, or native shard counts were removed. The measured build commands compile tests; they do not claim that every behavior suite was executed locally.
