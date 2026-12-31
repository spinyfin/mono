# Why the engine `app` crate compiled slowly

- **Date:** 2026-12-28, measurements finished 2026-12-29.
- **Source snapshot:** `38a59a1f8b977deeb1a7f2b50b6b2f4251e4eddf` ([mono#5659](https://github.com/spinyfin/mono/pull/5659)).
- **Config:** ordinary worker Bazel 9.3.3 (`--config=agent`: `ci-strip`, pipelined compilation, fastbuild), Rust 1.99.0, remote execution on the shared macOS workers at `grpc://rbe.dubh.org:50051`. Caches left on. Every measured build compiled a real source edit.
- **Status:** the largest cause is fixed in the change that adds this document (`tools/boss/engine/app/src/app/server_state_auto_traits.rs`). The other causes are listed with estimates and are not changed.

## Verdict

The largest cause was trait solving. Each `#[async_trait]` method made the compiler prove again that the server state is `Send` and `Sync`, one field at a time across its 112 fields. That was 46% of the library compile and 35% of the `app_test` compile. Declaring the two traits for `ServerState` removes it: the library compile fell from 113.1 s to 35.5 s in profiles taken under similar load.

In 15 before-and-after pairs of ordinary builds of the three `app` targets:

- **Work done fell.** Median 502.1 worker seconds per build before, 304.3 after (-197.8 s, -39%). It was lower after the fix in 12 of the 15 pairs.
- **Elapsed time did not change measurably.** Median 315.5 s before, 319.2 s after (+3.8 s, +1%). Waiting for a free worker is a large and variable part of elapsed time on the shared pool and hides the difference.
- **`app_test` itself is probably faster, but not clearly.** Median 140.9 s before, 101.7 s after (-39.1 s, -28%), but it was faster in only 9 of the 15 pairs. Its largest cost is now code generation, which this change does not touch.

The fix makes the build do less work at no cost in elapsed time. It does not by itself make `app_test` a fast action.

## Method

The profiles come from the compiler's own self-profiler (`-Zself-profile`), switched on through Bazel by `tools/rustc-profile/profile.sh` and read by `tools/rustc-profile/summarize_self_profile.py`. See [`tools/rustc-profile/README.md`](../../../rustc-profile/README.md) to take the same profile again.

Three kinds of evidence are used, in order of how much they can be trusted here:

1. **Query counts.** How many times the compiler ran each query is the same on every run of the same source. A count that falls means work was removed.
2. **Profile seconds.** Self time per compiler activity. The remote workers are shared, and the same compile ran 2.5 to 5 times slower in every phase when a worker was busy, so seconds from two profiles are compared only where the code-generation rows (which the fix does not touch) agree.
3. **Build measurements.** Ordinary builds without profiling, before and after, taking turns, with times from Bazel's execution log. These are the test of the fix.

`-Ztime-passes` was not usable: it prints to the compiler's standard error, which the build reads as JSON for pipelined actions.

## Where the time went

Self time is time spent in an activity itself, not in what it called. Self times add up to the compile.

### `app` library, full compile, before the fix

113.1 s of compiler wall time, 133.4 s of summed self time (code generation runs on several threads).

| Self s | Share |   Calls | Activity or query                     |
| -----: | ----: | ------: | ------------------------------------- |
|  61.94 | 46.4% | 548,997 | `evaluate_obligation` (trait solving) |
|  13.68 | 10.3% |      16 | `LLVM_module_codegen_emit_obj`        |
|   5.62 |  4.2% |       1 | `LLVM_passes`                         |
|   4.40 |  3.3% |      16 | `codegen_module`                      |
|   3.82 |  2.9% |  11,079 | `typeck_root` (type checking)         |
|   3.32 |  2.5% |  70,889 | `codegen_select_candidate`            |
|   3.28 |  2.5% |  96,968 | `type_op_prove_predicate`             |
|   3.07 |  2.3% |       1 | `expand_crate` (macro expansion)      |
|   2.92 |  2.2% |  16,835 | `optimized_mir`                       |
|   2.64 |  2.0% |  10,938 | `mir_borrowck`                        |

Trait solving was almost half of the compile. Type checking, macro expansion and linking were small. Who asked for the trait solving:

| Self s of `evaluate_obligation` |   Calls | Asked for by                                                     |
| ------------------------------: | ------: | ---------------------------------------------------------------- |
|                           26.30 | 129,602 | `check_coroutine_obligations`, during borrow checking            |
|                           32.25 |  66,150 | `optimized_mir`, while collecting the items to generate code for |
|                            2.36 | 160,527 | `typeck_root`                                                    |

The borrow-checking part also runs in the library's metadata action, which is why that action took almost as long as the full compile (100.7 s against 113.5 s in one build).

### `app_test`, before the fix

152.2 s of compiler wall time, 205.0 s of summed self time, a 299 MB object file.

| Self s | Share |   Calls | Activity or query              |
| -----: | ----: | ------: | ------------------------------ |
|  71.19 | 34.7% | 874,435 | `evaluate_obligation`          |
|  35.28 | 17.2% |      17 | `LLVM_module_codegen_emit_obj` |
|  14.81 |  7.2% |       1 | `LLVM_passes`                  |
|  14.45 |  7.0% |      16 | `codegen_module`               |
|   5.85 |  2.9% |  13,921 | `mir_borrowck`                 |
|   5.45 |  2.7% |  14,117 | `typeck_root`                  |
|   1.90 |  0.9% |       1 | `run_linker`                   |

`app_test` compiles the same sources again with the tests, so it pays the library's trait-solving cost a second time and then generates about three times as much code. Linking is under 2 s.

## The cause

A profile that records query keys (`--events default,args`) names the functions. It is a separate run, and it was a slower one: the same 129,602 calls under `check_coroutine_obligations` took 58.1 s in it, against 26.3 s in the table above, so read its seconds as shares. That time belonged to 176 functions, and the ten largest took 47.7 s of it (82%). All ten are `#[async_trait]` methods:

| Self s | Calls | Function                                          |
| -----: | ----: | ------------------------------------------------- |
|   9.25 | 2,696 | `worker_events::{impl#2}::dispatch_worker_event`  |
|   9.14 | 2,714 | `spoke_projection::{impl#3}::event`               |
|   6.50 | 2,041 | `tmux_teardown::{impl#3}::release_pane`           |
|   4.91 | 1,867 | `spoke_projection::{impl#3}::run_write`           |
|   4.53 | 1,915 | `spoke_projection::{impl#3}::proposal`            |
|   4.46 | 1,831 | `spoke_projection::{impl#3}::sweep`               |
|   3.66 |   265 | `spoke_projection::{impl#3}::decision_settled`    |
|   2.48 | 1,924 | `spoke_projection::{impl#3}::transcript_attached` |
|   1.67 |   557 | `server::{impl#3}::list_husk_candidates`          |
|   1.05 | 2,345 | `readoption::{impl#1}::converge_live_worker`      |

Sixty-one functions each ran more than 1,000 trait-solving queries, with a median of 1,871. Listing what one of them proved (`--items evaluate_obligation --within '...::sweep'`) shows the same walk each time:

```
<app::spoke_projection::ServerApplier as Sync>
<std::sync::Weak<app::ServerState> as Sync>
<app::ServerState as Sync>
<app::ServerState as Send>
... then one or more predicates for each of the 112 fields of ServerState
```

`#[async_trait]` turns `async fn` in a trait into a method that returns `Pin<Box<dyn Future + Send + 'async_trait>>`, so the compiler has to prove that each method's future is `Send`. A future that holds a handle to the server state is `Send` only if `ServerState` is `Send` and `Sync`. No impl says so: both are inferred from the fields, which means proving the same for each of the 112 fields and for everything those fields hold.

The compiler caches such a proof for the whole crate only when it was made with no where-clauses in scope. An `#[async_trait]` method always has some (`'life0: 'async_trait`, `Self: 'async_trait`), so each of these methods made the whole proof again for itself, and made it once more when its optimized body was built. Ordinary `async fn`s do not have those clauses and share one cached result, which is why the crate's roughly 1,700 `async fn`s did not show up and its 92 `#[async_trait]` blocks did. This account of the cache is inferred from the query keys in the profile, which carry the where-clauses, and from the experiment below. It was not checked against the compiler's source.

So the count of async sites is not the cause on its own. The cause is the product of three things: methods that must prove `Send` under their own where-clauses, a state type they all reach, and the number of fields in that type.

## Experiment

One change was tried before choosing: declare `Send` and `Sync` for `ServerState` explicitly, so the proof is one step for every method. Nothing else was changed. Library profile, same source otherwise:

|                                                                 |  Before | With the declaration |
| --------------------------------------------------------------- | ------: | -------------------: |
| `evaluate_obligation` calls                                     | 548,997 |              311,014 |
| `evaluate_obligation` self s                                    |   61.94 |                 6.69 |
| `mir_borrowck` total s                                          |   47.98 |                10.65 |
| `optimized_mir` total s                                         |   36.83 |                 6.85 |
| `LLVM_module_codegen_emit_obj` self s (untouched by the change) |   13.68 |                11.66 |
| `LLVM_passes` self s (untouched by the change)                  |    5.62 |                 5.73 |

The two code-generation rows agree to within 15%, so the two runs saw similar load and the seconds can be compared. The calls that remain are cheap: 43% fewer calls, 89% less time.

A second idea, rewriting the heaviest methods so that they hand a boxed `dyn Future + Send` to a plain `async fn`, was costed from the same profile and not tried. After the declaration the heaviest method spends 0.64 s in trait solving and all of them together under 7 s, so there is little left for it to save compared with the 55.25 s of `evaluate_obligation` self time the declaration removed (`61.94` to `6.69` s; calls `548,997` to `311,014`). Code generation (`LLVM_*` and `codegen_module`) could not be tested by a small experiment because shrinking it requires splitting tests or code out of the crate, which was outside the scope of a small targeted change. Both are recorded as deferred scope rather than run here.

## The fix

`tools/boss/engine/app/src/app/server_state_auto_traits.rs` declares `unsafe impl Send for ServerState` and `unsafe impl Sync for ServerState`, and keeps the check the compiler used to do by inference: a compile-time function takes `&ServerState` apart naming every field, with no `..`, and passes each field to a function that accepts only `Send + Sync` values. A new field that is left out of the list does not compile, and neither does a field that is not `Send + Sync`. The declaration therefore cannot say more than the fields allow. It changes no behaviour at run time.

Profiles of the changed tree, taken with `profile.sh`:

|                                                                  |  Before |   After |
| ---------------------------------------------------------------- | ------: | ------: |
| `app` library: `evaluate_obligation` calls                       | 548,997 | 311,638 |
| `app` library: `evaluate_obligation` self s                      |   61.94 |    8.40 |
| `app` library: compiler wall s                                   |   113.1 |    35.5 |
| `app` library: `LLVM_module_codegen_emit_obj` self s (untouched) |   13.68 |   11.90 |
| `app_test`: `evaluate_obligation` calls                          | 874,435 | 464,750 |
| `app_test`: `check_coroutine_obligations` total s                |   47.61 |   10.00 |
| `app_test`: `mir_borrowck` total s                               |   89.74 |   21.55 |

The library rows compare like with like: the untouched code-generation row is within 13%. The `app_test` "after" profile was taken on a busy worker (its code-generation rows are 2.3 to 2.5 times the "before" profile's), so its seconds understate the gain and only the counts and the two borrow-checking rows, which fell anyway, are shown.

## Before and after in real builds

Fifteen rounds were run on 2026-12-28 and 2026-12-29. Each round made one new small edit to an engine source file that all three targets compile (a doc comment and a constant with a new value, in `tools/boss/engine/app/src/unpark.rs`), then built `//tools/boss/engine/app:app`, `:app_test_support` and `:app_test` once without the fix and once with it, with the same edit on both sides. Odd rounds built "before" first and even rounds built "after" first, so that load on the workers fell on both sides. The builds used the ordinary worker flags, with nothing passed to turn a cache off. Every one of the 30 builds succeeded and executed the same 8 actions with no cache hits among them: the four `app` compiles, and `engine_lib` (metadata and full), `bossctl_lib` and `bossctl`, which `app_test` needs as data. Times are from `--execution_log_json_file`, read with `tools/rustc-profile/action_times.py`; elapsed time and critical path are Bazel's own.

| Per build, 15 rounds          | Median before | Median after |        Change |   Range before |    Range after | Lower after in |
| ----------------------------- | ------------: | -----------: | ------------: | -------------: | -------------: | -------------: |
| Elapsed s                     |         315.5 |        319.2 |    +3.8 (+1%) | 191.7 to 815.2 | 103.4 to 563.5 |       10 of 15 |
| Critical path s               |         313.4 |        318.4 |    +5.0 (+2%) | 188.6 to 814.4 | 101.5 to 562.3 |       10 of 15 |
| Worker seconds, all 8 actions |         502.1 |        304.3 | -197.8 (-39%) | 282.3 to 698.1 | 174.6 to 681.9 |       12 of 15 |
| Queue seconds, all 8 actions  |         325.2 |        308.1 |   -17.2 (-5%) | 14.5 to 1255.4 |   0.0 to 837.2 |        9 of 15 |
| `Rustc :app` s                |         103.1 |         61.5 |  -41.7 (-40%) |  56.3 to 215.1 |  34.7 to 147.6 |       11 of 15 |
| `RustcMetadata :app` s        |          81.5 |         50.1 |  -31.4 (-39%) |  53.9 to 188.1 |  24.2 to 114.7 |       10 of 15 |
| `Rustc :app_test_support` s   |         119.2 |         54.7 |  -64.5 (-54%) |  47.9 to 179.2 |  24.9 to 144.8 |       11 of 15 |
| `Rustc :app_test` s           |         140.9 |        101.7 |  -39.1 (-28%) |  76.0 to 279.0 |  59.8 to 252.9 |        9 of 15 |

Worker seconds is the sum of the time each action ran on a worker. Queue seconds is the sum of the time each action waited for one. Action rows are time on the worker only.

How to read it:

- **Worker seconds** is the measure that stands clear of the noise. If the fix did nothing, "lower after" in 12 or more of 15 pairs would happen by chance about 1 time in 28 (sign test, two-sided). The means agree with the medians: 489.1 before, 336.0 after (-31%). The other four actions together took 23 s on both sides.
- **Elapsed time and critical path** show no measurable change. The ranges overlap completely, and "lower after" in 10 of 15 pairs is what chance gives about 1 time in 3. The reason is queueing. `app_test` needs `bossctl`, which needs `bossctl_lib`, then `engine_lib`, then the `app` metadata action, so the critical path waits for a worker four times in a row. The median wait was 46 s per action before and 43 s after, and it ranged from 0 to 152 s. In the three rounds where both builds waited less than 70 s in total, elapsed time went from 193.3 to 154.7 s, from 288.7 to 103.4 s and from 191.7 to 122.3 s. Three rounds chosen after the fact are an observation, not proof.
- **`app_test`** has the widest spread of the four compiles on both sides. Its median fell by 28%, but with 9 of 15 pairs it cannot be called clearly faster. The profiles say why: the fix took about 55 s out of its analysis phase (87.5 s to 32.1 s), and what is left is mostly code generation on 16 threads, which slowed by a factor of 2.3 to 2.5 in the one profile taken on a busy worker.
- **The same compile on the same worker.** The last five rounds also recorded which worker ran each action (`--remote_grpc_log`). The four `app` compiles of one build were spread over three or four of the eight workers seen, so a slow sample is mostly other builds' load on that worker. Where one worker ran the same action on both sides, "after" was faster in all nine cases. Four of them: `app_test_support` took 179.2 and 137.3 s before and 67.3 and 52.4 s after on one worker; the library took 103.1, 122.5 and 109.0 s before and 75.2 s after on another; the metadata action took 83.5 s before and 31.4, 45.2 and 45.6 s after on a third; `app_test` took 279.0 s before and 85.7 s after on a fourth.

All 15 rounds, in seconds (b is before, a is after):

| Round | Elapsed b | Elapsed a | Worker s b | Worker s a | `app` b | `app` a | Metadata b | Metadata a | `app_test_support` b | `app_test_support` a | `app_test` b | `app_test` a |
| ----: | --------: | --------: | ---------: | ---------: | ------: | ------: | ---------: | ---------: | -------------------: | -------------------: | -----------: | -----------: |
|     1 |     326.7 |     255.2 |      378.5 |      331.6 |    81.8 |    94.6 |       76.1 |       81.2 |                 91.1 |                 24.9 |        101.8 |        105.3 |
|     2 |     815.2 |     523.6 |      510.6 |      367.0 |   140.4 |    55.6 |       86.2 |       37.6 |                143.4 |                 48.2 |        111.4 |        199.9 |
|     3 |     360.6 |     347.1 |      553.7 |      174.6 |   101.3 |    43.6 |      158.2 |       24.2 |                168.6 |                 28.2 |        101.8 |         59.8 |
|     4 |     377.2 |     479.6 |      404.7 |      304.3 |   108.9 |    53.1 |       53.9 |       58.7 |                 98.1 |                 54.4 |        131.5 |        113.9 |
|     5 |     293.2 |     317.6 |      471.9 |      681.9 |    91.3 |   140.5 |       81.5 |      114.7 |                120.1 |                144.8 |        145.6 |        252.9 |
|     6 |     193.3 |     154.7 |      437.2 |      266.2 |    56.3 |    57.5 |       60.1 |       63.2 |                119.2 |                 71.1 |        185.4 |         63.8 |
|     7 |     287.2 |     519.0 |      336.0 |      441.8 |    79.9 |   147.6 |       58.5 |       72.7 |                 75.9 |                 93.9 |        107.8 |        110.9 |
|     8 |     511.8 |     397.3 |      282.3 |      301.5 |    65.1 |    34.7 |       66.5 |       50.1 |                 62.5 |                 40.1 |         76.0 |        152.9 |
|     9 |     508.6 |     463.6 |      576.5 |      450.0 |   169.5 |   102.0 |       77.3 |       29.0 |                100.5 |                118.2 |        204.9 |        172.3 |
|    10 |     275.8 |     319.2 |      686.9 |      350.2 |   215.1 |    52.6 |      188.1 |       57.1 |                166.3 |                124.7 |         81.4 |         92.9 |
|    11 |     288.7 |     103.4 |      698.1 |      237.1 |   103.1 |    69.1 |      115.4 |       31.4 |                179.2 |                 32.5 |        279.0 |         85.7 |
|    12 |     191.7 |     122.3 |      520.3 |      256.1 |   153.7 |    67.8 |       86.9 |       45.2 |                116.3 |                 67.3 |        140.9 |         62.2 |
|    13 |     315.5 |     563.5 |      465.5 |      250.3 |    76.5 |    51.7 |       71.1 |       37.3 |                144.0 |                 52.4 |        140.9 |         61.4 |
|    14 |     291.8 |     238.9 |      512.7 |      365.3 |   122.5 |    75.2 |      107.9 |       88.9 |                 47.9 |                 80.7 |        208.4 |        101.7 |
|    15 |     395.7 |     276.3 |      502.1 |      262.7 |   109.0 |    61.5 |       83.5 |       45.6 |                137.3 |                 54.7 |        158.4 |         81.7 |

These builds ran on the macOS workers. The CI figures that prompted this work (214 s median for `app_test`) are from Linux agents and were not re-measured here; CI on the change itself is the first like-for-like sample.

## What is left

Ranked by what the profiles of the changed tree show. Savings are estimates from profile self time, not measurements.

| Cause                                                                 | Where                                 |                                                             Estimated saving | Notes                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| --------------------------------------------------------------------- | ------------------------------------- | ---------------------------------------------------------------------------: | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Code generation of the test binary                                    | `app_test`                            | estimate: up to ~65 s summed self time (~16 to 33 s if 25–50% of tests move) | Now the largest part of `app_test`: about 65 s of self time on a quiet worker (`LLVM_module_codegen_emit_obj` 35.28 s, `LLVM_passes` 14.81 s, `codegen_module` 14.45 s), summed across 16 threads rather than elapsed time, for a 299 MB object file from one crate. The estimate assumes cost scales roughly linearly with code moved out of `app_test` into separate test crates. It is also the part that slows most on a busy worker. Not a change for this PR. |
| `Send` proofs made while collecting items to generate                 | `app_test`                            |                                                              about 7 to 17 s | The fix cut these calls from 64,581 to 14,485 but the time only from 20.9 s to 16.9 s (the second figure from a busy worker, so perhaps 7 s on a quiet one). The library has 2.7 s of it. A few costly proofs remain that only the test build makes. Naming them needs a query-key profile of `app_test`, which is larger than the remote store accepts for one output.                                                                                             |
| `Send` proofs for the bodies of the heaviest `#[async_trait]` methods | `app`, `app_test_support`, `app_test` |                                                        under 7 s per compile | `spoke_projection::{impl#3}::event`, `worker_events::{impl#2}::dispatch_worker_event`, `readoption::{impl#1}::converge_live_worker` and about ten more, at 0.2 to 0.6 s each. Each could hand a boxed future to a plain `async fn`.                                                                                                                                                                                                                                 |
| Code generation of the library                                        | `app`                                 |  estimate: up to ~21 s summed self time (~5 to 11 s if 25–50% of code moves) | About 21 s of self time (`LLVM_*`, `codegen_module`) summed across 16 code-generation units rather than elapsed time. The estimate assumes cost scales roughly linearly with code moved out of `app`.                                                                                                                                                                                                                                                               |
| Type checking and macro expansion                                     | `app`                                 |                                                            none worth taking | 2.8 s and 1.0 s of self time after the fix.                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Linking                                                               | `app_test`                            |                                                                         none | 2 to 4 s.                                                                                                                                                                                                                                                                                                                                                                                                                                                           |

## Not answered

- **Why `app_test` rose from 97 s to 109-132 s in December while its test source shrank.** The cost found here grows with the number of `#[async_trait]` methods that reach the server state times the number of fields it has, and does not depend on test source size, so it fits the direction. It was not traced commit by commit.
- **Whether a different compiler back end still matters.** [mono#3878](https://github.com/spinyfin/mono/pull/3878) found about 35 of 44 s was front-end work. With the trait solving gone, code generation is the larger share of `app_test`, so that trial would give a different answer now.

## Follow-up: the trait proofs left in `app_test` (2026-12-30)

After [mono#5755](https://github.com/spinyfin/mono/pull/5755) landed, a fresh default profile of `//tools/boss/engine/app:app_test` on a quiet worker (`78.7 s` remote execution, `LLVM_module_codegen_emit_obj` `37.98 s` vs `35.28 s` before, `LLVM_passes` `13.81 s` vs `14.81 s`, `codegen_module` `11.65 s` vs `14.45 s`) showed:

- `evaluate_obligation`: `14.79 s` self time (`11.2%`), `497,780` calls.
- Under `optimized_mir`: **`6.897 s`** (`23,273` calls; `6.855 s` / `18,344` calls under `optimized_mir < items_of_instance < monomorphization_collector_graph_walk`).
- Under `check_coroutine_obligations`: **`6.598 s`** (`42,231` calls; `6.549 s` / `21,701` calls under `check_coroutine_obligations < mir_borrowck`).

That was well above 3 s, so we added an opt-in in-action filter (`tools/rustc-profile/slim_self_profile.cc`, enabled via `profile.sh --events default,args --filter` and `--@rules_rust//rust/settings:zself_profile_filter=//tools/rustc-profile:slim_self_profile`) to capture `app_test` query keys within the remote store's 512 MB compressed upload limit. The filter shrank the raw `9.43 GB` profile to `572 MB` uncompressed (`209.7 MB` string data, `11.3M` events, `465,819` ancestor keys, `153,014` target keys) in `36.96 s` inside the remote action.

### Named causes

The filtered `default,args` profile (`5.99 s` `evaluate_obligation`, `497,780` calls; `3.076 s` `check_coroutine_obligations`, `2.434 s` `optimized_mir`; faster worker with `LLVM_module_codegen_emit_obj` `16.13 s`) showed that the remaining time was **not** a single un-annotated struct. It was the same large coroutine `Send` tree being re-proved under every `#[async_trait]` caller's own where-clauses, in both `check_coroutine_obligations` and `optimized_mir`.

Top callers from `summarize_self_profile.py --callers evaluate_obligation` (`args` profile seconds):

| Self s | Calls | Caller                                                                                                                |
| -----: | ----: | --------------------------------------------------------------------------------------------------------------------- |
|  0.386 | 1,413 | `check_coroutine_obligations(boss_engine_app::app::worker_events::{{impl}}[2]::dispatch_worker_event)`                |
|  0.381 | 1,432 | `check_coroutine_obligations(boss_engine_app::app::spoke_projection::{{impl}}[3]::event)`                             |
|  0.376 | 1,429 | `optimized_mir(boss_engine_app::app::spoke_projection::{{impl}}[3]::event)`                                           |
|  0.375 | 1,410 | `optimized_mir(boss_engine_app::app::worker_events::{{impl}}[2]::dispatch_worker_event)`                              |
|  0.330 |   839 | `check_coroutine_obligations(boss_engine_app::app::test_api::worker_traits::{{impl}}[9]::dispatch_live_worker_state)` |
|  0.188 |   303 | `mir_borrowck(boss_engine_app::app::{{impl}}[11]::nudge_worker)`                                                      |
|  0.186 | 1,042 | `check_coroutine_obligations(boss_engine_app::app::readoption::{{impl}}[1]::converge_live_worker)`                    |
|  0.185 |   299 | `optimized_mir(boss_engine_app::app::{{impl}}[11]::nudge_worker)`                                                     |
|  0.166 |   943 | `optimized_mir(boss_engine_app::app::readoption::{{impl}}[1]::converge_live_worker)`                                  |
|  0.162 |   905 | `check_coroutine_obligations(boss_engine_app::app::server::{{impl}}[3]::list_husk_candidates)`                        |
|  0.125 |   513 | `check_coroutine_obligations(boss_engine_app::app::spoke_projection::{{impl}}[3]::decision_settled)`                  |
|  0.105 | 1,259 | `optimized_mir(boss_engine_app::app::test_api::proposal_adapter::{{impl}}::dispatch_fixture_request)`                 |
|  0.098 |   793 | `optimized_mir(boss_engine_app::app::pane_ops::{{impl}}[31]::send_interrupt_key)`                                     |
|  0.098 |   798 | `mir_borrowck(boss_engine_app::app::pane_ops::{{impl}}[31]::send_interrupt_key)`                                      |
|  0.096 |   294 | `optimized_mir(boss_engine_app::app::worker_spawner::{{impl}}::reestablish_progress_ingress)`                         |
|  0.095 |   798 | `check_coroutine_obligations(boss_engine_app::app::blocking_dialog::{{impl}}[1]::resubmit_prompt)`                    |
|  0.085 | 1,246 | `optimized_mir(boss_engine_app::app::test_api::worker_traits::{{impl}}[8]::deliver_app_response)`                     |
|  0.075 | 1,231 | `check_coroutine_obligations(boss_engine_app::app::test_api::worker_traits::{{impl}}::send_to_app_request)`           |
|  0.074 | 1,230 | `check_coroutine_obligations(boss_engine_app::app::test_api::worker_traits::{{impl}}[6]::converge_live_worker)`       |
|  0.073 | 1,236 | `mir_borrowck(boss_engine_app::app::test_api::worker_traits::{{impl}}::abort_worker_spawn)`                           |

`summarize_self_profile.py --items evaluate_obligation --within` showed the identical witness list under both `spoke_projection::{{impl}}[3]::event` (`where [app::spoke_projection::ServerApplier: ...]`) and `worker_events::{{impl}}[2]::dispatch_worker_event` (`where [app::worker_events::ServerEventSink: ...]`):

- `{coroutine witness@tools/boss/engine/app/src/app/worker_events.rs:202:3: 205:2} as Send` (`0.017`–`0.019 s`)
- `{coroutine witness@tools/boss/engine/app/src/app/worker_events.rs:232:3: 413:2} as Send` (`0.014`–`0.015 s`)
- `{coroutine witness@tools/boss/engine/app/src/app/worker_events.rs:684:11: 1331:2} as Send` (`0.013 s`)
- followed by `parked_delivery.rs` (`384`, `434`, `444`), `readoption.rs` (`73`, `87`, `274`, `646`), `acp_workers.rs:567`, `wait_resume.rs:107`, `worker_events.rs` (`1463`, `1954`, `2050`, `2103`, `2198`, `2262`, `2392`, `2700`), `pane_delivery.rs` (`718`, `728`, `955`), and `probe_dispatch.rs` (`36`, `318`).

### Fix and profile comparison

`dispatch_staged_worker_event_fanout`, `dispatch_live_worker_state_outcome`, and `dispatch_request` already boxed their futures on the heap with `boss_engine_utils::heap_future::on_heap`, returning concrete `Pin<Box<Fut>>` types that let the entire nested coroutine tree leak into every caller's `Send` proof. Erasing those three boundaries — plus `converge_terminal_execution` in `readoption.rs` — to `Pin<Box<dyn Future<Output = ...> + Send + '_>>` makes each caller's `Send` proof a single step without changing runtime behaviour or adding extra allocations on the three existing `on_heap` paths.

Comparing the default `app_test` profiles (counts are exact; seconds are normalized by untouched `LLVM_module_codegen_emit_obj`, which was `37.98 s` before and `18.72 s` after on a faster worker):

| Metric                                                                                 |  Before |   After |          Change |
| -------------------------------------------------------------------------------------- | ------: | ------: | --------------: |
| `evaluate_obligation` total calls                                                      | 497,780 | 488,223 |  -9,557 (-1.9%) |
| `evaluate_obligation` under `optimized_mir` calls                                      |  23,273 |  19,823 | -3,450 (-14.8%) |
| `evaluate_obligation` under `check_coroutine_obligations` calls                        |  42,231 |  35,629 | -6,602 (-15.6%) |
| `evaluate_obligation` / `LLVM_module_codegen_emit_obj`                                 |   0.389 |   0.215 |          -44.8% |
| `optimized_mir` → `evaluate_obligation` / `LLVM_module_codegen_emit_obj`               |   0.182 |   0.087 |          -52.1% |
| `check_coroutine_obligations` → `evaluate_obligation` / `LLVM_module_codegen_emit_obj` |   0.174 |   0.099 |          -43.2% |
| `typeck_root` / `LLVM_module_codegen_emit_obj` (untouched sanity check)                |   0.141 |   0.143 |           +1.4% |

### Paired ordinary builds (10 rounds)

Ten alternating rounds built `//tools/boss/engine/app:app`, `:app_test_support`, and `:app_test` with a fresh edit to `tools/boss/engine/app/src/metrics_init.rs` per round (odd rounds before-first, even rounds after-first; caches left on; queueing was `0.0`–`0.1 s` across all 20 builds).

| Per build, 10 rounds        | Median before | Median after |        Change |   Mean before → after | Lower after in |
| --------------------------- | ------------: | -----------: | ------------: | --------------------: | -------------: |
| Elapsed s                   |          45.1 |         46.1 |  +1.0 (+2.2%) |  55.8 → 45.8 (-17.9%) |        8 of 10 |
| Critical path s             |          44.7 |         45.8 |  +1.1 (+2.6%) |  55.2 → 45.4 (-17.7%) |        8 of 10 |
| Worker s (all 8 actions)    |         138.3 |        127.7 | -10.6 (-7.7%) | 142.5 → 130.4 (-8.5%) |        7 of 10 |
| Queue s (all 8 actions)     |           0.0 |          0.0 |           0.0 |                     — |        5 of 10 |
| `Rustc :app` s              |          28.4 |         27.6 |  -0.8 (-2.9%) |   31.0 → 29.8 (-4.0%) |        5 of 10 |
| `RustcMetadata :app` s      |          22.6 |         18.5 | -4.1 (-18.0%) |  25.6 → 20.9 (-18.3%) |        8 of 10 |
| `Rustc :app_test_support` s |          33.2 |         27.4 | -5.8 (-17.4%) |  33.6 → 28.2 (-16.0%) |        8 of 10 |
| `Rustc :app_test` s         |          37.8 |         40.9 |  +3.1 (+8.3%) |   41.3 → 41.5 (+0.6%) |        5 of 10 |

- Total worker seconds, `RustcMetadata :app`, and `Rustc :app_test_support` all dropped cleanly.
- On `app_test` alone (`30.5`–`57.1 s` range) and in median elapsed time (`+1.0 s`, even though 8 of 10 pairs were lower after), the ~2–3 s front-end saving does not rise clearly above code-generation variance. The PR is therefore left as a draft.
