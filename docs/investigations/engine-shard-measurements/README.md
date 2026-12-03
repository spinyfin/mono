# Engine shard measurements

Measured on December 3, 2026, using the configured macOS remote executor.
The resolved `rules_rust` source revision is
`758147dd86789502a35148530b6e80edb713bc3c` (rules_rs 0.2.5's
`rs/rules_rust.bzl`). `MODULE.bazel` applies
`third_party/patches/rules_rs-rules_rust-test-wrapper.patch` through
`rules_rust.patch(...)`.

## Method

Three forced full-suite samples were collected for each shard layout, in
baseline-then-proposed order. The baseline uses the original BUILD files;
the proposed layout uses this PR's counts. Both retain the hung-forwarder
`exec sleep` fix, so this comparison isolates the shard-count changes rather
than measuring that fix again.

Before each sample, every non-manual Rust test's crate root received a distinct
empty `#[cfg(test)] #[test] fn measurement_before_1() {}` (with the layout and
round in the name). Shell test sources received a distinct comment. Twin tests
share their underlying Rust binary and therefore the same edit. These temporary
edits forced new test action inputs through normal caching; no cache policy,
environment key, or cache storage was changed. The empty test adds one case per
Rust binary, in the same sorted position in each round. All edits were restored
before final validation and the real-target partition audit.

Each sample ran these commands sequentially, waiting for exit 0:

```sh
bazel build //tools/boss/engine/...
bazel test //tools/boss/engine/... \
  --remote_download_regex='.*testlogs/.*\.(log|xml)$' \
  --build_event_json_file=<sample>.json \
  --nobuild_event_json_file_path_conversion
```

The build precompiles the suite. The separately measured test command includes
analysis, remote scheduling, execution and result collection, but no outstanding
Rust compilation. Credential-only probes are tagged `manual` and are excluded
by the wildcard. Every sample covers 113 test targets. Bazel's build event
protocol reports **149 fresh remote shard executions per baseline sample** and
**201 per proposed sample**, with **zero local or remote test-result cache hits**
in all six samples. Build cache hits remain enabled and are expected.

## Suite wall time

| Layout   | Run | Prebuild wall seconds | Suite wall seconds | Slowest shard (one-based) | Shard seconds |
| -------- | --: | --------------------: | -----------------: | ------------------------- | ------------: |
| Baseline |   1 |               558.159 |            149.197 | work_db_test / 1          |       122.453 |
| Baseline |   2 |               448.511 |            147.731 | work_db_test / 1          |       135.860 |
| Baseline |   3 |               175.129 |            108.473 | recovery_jj_046_test / 1  |       105.081 |
| Proposed |   1 |               259.616 |             75.990 | driver_test / 23          |        44.500 |
| Proposed |   2 |               150.974 |             69.128 | recovery_test / 6         |        64.123 |
| Proposed |   3 |               104.458 |             59.320 | recovery_jj_046_test / 6  |        51.771 |

Median suite wall time falls from **147.731 to 69.128 seconds (53.2%)**.
Median suite-slowest-shard time falls from **122.453 to 51.771 seconds**.
These are measured suite times, not sums of target maxima. The sequential
sampling does not control executor load; unchanged targets vary too, so this
does not establish that all of the wall-time improvement was caused by sharding.
There is no attribution of individual regressions to host contention.

## Count decisions and target tails

The table shows each run's slowest shard in seconds, followed by its median.
All changed targets improve on that median; retain the measured proposed counts.
Counts aim to remove the unsharded tail and put most changed target tails around
15–50 seconds without an unbounded increase in test actions. They are a measured
tradeoff, not a claim that the counts are optimal.

| Target                        | Shards before → after | Before runs           | After runs          | Median before → after |
| ----------------------------- | --------------------- | --------------------- | ------------------- | --------------------- |
| app:app_test                  | 4 → 8                 | 48.039, 70.1, 42.9    | 34.515, 32.4, 29.8  | 48.0 → 32.4           |
| completion:completion_test    | 4 → 6                 | 34.908, 29.1, 29.3    | 18.284, 28.4, 22.0  | 29.3 → 22.0           |
| core:engine_lib_test          | 7 → 12                | 51.576, 73.5, 62.5    | 34.618, 32.2, 24.9  | 62.5 → 32.2           |
| core:engine_lib_jj_046_test   | 7 → 12                | 54.565, 92.0, 63.6    | 35.026, 36.1, 25.5  | 63.6 → 35.0           |
| driver:driver_test            | 16 → 32               | 88.031, 86.5, 61.1    | 44.500, 54.8, 46.6  | 86.5 → 46.6           |
| recovery:recovery_test        | 1 → 6                 | 43.048, 58.6, 52.9    | 33.834, 64.1, 43.7  | 52.9 → 43.7           |
| recovery:recovery_jj_046_test | 1 → 6                 | 101.958, 133.5, 105.1 | 25.977, 50.6, 51.8  | 105.1 → 50.6          |
| spoke:spoke_test              | 1 → 4                 | 45.846, 40.6, 20.7    | 15.507, 23.6, 15.6  | 40.6 → 15.6           |
| work-db:work_db_test          | 1 → 8                 | 122.453, 135.9, 49.0  | 29.466, 38.0, 37.8  | 122.5 → 37.8          |
| worker-bin:worker-bin_test    | 1 → 1                 | 1.242, 1.061, 1.663   | 1.636, 1.756, 1.712 | 1.242 → 1.712         |
| core:no_gh_pr_merge_test      | 1 → 1                 | 1.076, 0.882, 1.485   | 0.950, 1.623, 0.620 | 1.076 → 0.950         |

Worker-bin and the no-merge guard are included explicitly: neither is a tail
target in these measurements, and neither warrants more shards. Recovery's
proposed shard 6 remains a tail in two runs; adding shards does not guarantee
shorter duration when a shard contains a slow individual test. Work-db's third
baseline is much faster than the first two; the full range remains visible.

## Complete target and shard data

- [Baseline: every target and shard, all three runs](before.csv)
- [Proposed: every target and shard, all three runs](after.csv)

Each CSV row is one target in one run. `target_span_seconds` is the interval
from its earliest test-attempt start to latest finish, rather than a sum of
shard times. Shard fields use `one-based-index:value` pairs separated by
semicolons; `shard_seconds` comes from `testAttemptDurationMillis`, provenance
from `executionInfo.strategy` and the cache flags, and queue seconds from
`executionInfo.timingBreakdown`. The detailed CSV values are authoritative;
the tail table rounds most values to tenths for readability.

## Partition regression guard

`//tools/test-sandbox:test_filter_guard_test` exercises the patched real Rust
wrapper. Its partition case uses four shards, checks status-file acknowledgement
for every shard, and compares the sorted concatenation of executed names with
the unsharded run's names. Equality includes multiplicity, so either duplicate
execution or a missing name fails. The same guard tests inherited filter
isolation and filter/shard composition. The separate synthetic partition
harness was removed in favor of extending this existing implementation.

## Exact partition audit on a real engine target

After restoring all measurement edits, enumerated the actual spoke integration
test inventory through Bazel, with sharding disabled and no test filter:

```sh
bazel test //tools/boss/engine/spoke:spoke_test \
  --test_sharding_strategy=disabled --test_arg=--list \
  --remote_download_regex='.*testlogs/.*\.(log|xml)$' \
  --build_event_json_file=inventory.json
```

The unsharded libtest listing contains **31 names**. The subsequent normal
full-repository `bazel test` invocation ran the same restored target with its
configured four shards. All four were fresh remote executions, with no local
or remote test-result cache hits. Parsed every `test <name> ... ok` line from
the four `test.log` outputs named by its build events, preserving multiplicity,
and compared against the full listing's `<name>: test` lines.

| One-based shard | Executed tests | Execution seconds |
| --------------: | -------------: | ----------------: |
|               1 |              8 |            26.577 |
|               2 |              8 |            15.119 |
|               3 |              8 |            11.376 |
|               4 |              7 |             2.228 |

**Inventory: 31; total executions: 31; unique executed names: 31; missing: 0;
extra: 0; duplicate names: 0.** [Every test name and its shard](spoke-partition.csv)
is recorded for inspection. Each shard is nonempty and smaller than the full
inventory; together they cover the inventory exactly once. This audits a real
engine integration target, independently of the synthetic regression fixture.
