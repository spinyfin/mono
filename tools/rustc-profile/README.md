# Profiling a slow Rust compile

Use this when one Rust target takes much longer to compile than its size explains, or when it has become slower. It takes the compiler's own self-profile through Bazel and says where the time went: by compiler phase, by query, and by the function a query was working on.

## Take a profile

```sh
tools/rustc-profile/profile.sh //tools/boss/engine/app:app //tools/boss/engine/app:app_test
```

The script builds the targets with `-Zself-profile`, copies each profile (`*.mm_profdata`) into a new directory with a summary beside it, and prints how long the compile actions took on the remote workers. `--out DIR` chooses the directory.

A target must opt in before it can be profiled. In its `BUILD.bazel`:

```starlark
load("//tools/rustc-profile:defs.bzl", "RUSTC_PROFILE_ENV", "RUSTC_SELF_PROFILE_EVENTS")

rust_library(
    name = "example",
    zself_profile_events = RUSTC_SELF_PROFILE_EVENTS,
)

rust_test(
    name = "example_test",
    rustc_env = RUSTC_PROFILE_ENV,  # tests and binaries only
    zself_profile_events = RUSTC_SELF_PROFILE_EVENTS,
)
```

Both settings are empty in an ordinary build, so opting in does not change the target's action or its cache key. The engine `app` library, `app_test` and `app_test_support` have opted in.

## Read the summary

The first table is self time by compiler activity or query: time spent in that activity itself, not in what it called. Self times add up to the compile, so the percentages are shares of it. Start there:

| Where the time is                                | What it usually means                                                                           |
| ------------------------------------------------ | ----------------------------------------------------------------------------------------------- |
| `LLVM_*`, `codegen_module`                       | Code generation: too much code, often generic code instantiated many times.                     |
| `typeck_root`, `mir_borrowck`                    | Type checking and borrow checking of large function bodies.                                     |
| `evaluate_obligation`, `type_op_prove_predicate` | Trait solving: the compiler is proving bounds such as `Send`, usually the same ones many times. |
| `expand_crate`                                   | Macro expansion.                                                                                |
| `run_linker`, `link_*`                           | Linking.                                                                                        |

The second set of tables shows who asked for `evaluate_obligation`. For any other query, run the summarizer yourself:

```sh
tools/rustc-profile/summarize_self_profile.py out/app.mm_profdata --callers typeck_root --top 40
```

## Name the functions

The default profile does not record what a query ran on. To see which functions cost the time, record query keys:

```sh
tools/rustc-profile/profile.sh --events default,args //tools/boss/engine/app:app
```

The `--callers` tables then end with self time by function, and two more options become useful:

```sh
# The costliest keys of one query, for example the predicates that were proved.
summarize_self_profile.py out/app.mm_profdata --items evaluate_obligation

# The same, for the work done on behalf of one function.
summarize_self_profile.py out/app.mm_profdata --items evaluate_obligation --within 'worker_events::{{impl}}[2]::dispatch_worker_event'

# Self time of each query added up by module, two path segments deep.
summarize_self_profile.py out/app.mm_profdata --modules 2
```

`--within` takes any text from a query key as the function tables print it. It looks at the first 300 characters of a key.

## Limits worth knowing

- **Compare counts before seconds.** The remote workers are shared, and the same compile has run 2.5 to 5 times slower in every phase when a worker was busy. The number of times a query ran is the same on every run of the same source. Use counts to tell whether work was removed, and several runs to tell how much time that saved.
- **Recording query keys is expensive.** For the `app` library it adds about a minute to the compile (`self_profile_alloc_query_strings` in the summary; ignore that row) and writes a file of about 7.5 GB. Profile one library at a time this way. `app_test` with query keys writes about 9.4 GB, more than the remote store accepts for one output (512 MB compressed), so pass `--filter` to run `slim_self_profile` inside the build action before upload:

  ```sh
  tools/rustc-profile/profile.sh --events default,args --filter //tools/boss/engine/app:app_test
  ```

  `slim_self_profile` (`--@rules_rust//rust/settings:zself_profile_filter=//tools/rustc-profile:slim_self_profile`) drops `QueryCacheHitCount` events, preserves every interval event (so counts, self times, total times, and caller chains match the unfiltered profile), and keeps query keys only for `evaluate_obligation` (or the comma-separated labels in `RUSTC_SELF_PROFILE_KEEP_ARGS`) and the enclosing query frames on the stack when a target query runs. Output strings are flattened and capped at 200 MB (`RUSTC_SELF_PROFILE_MAX_STRING_BYTES`), keeping the uploaded profile well under the remote limit while remaining readable by `summarize_self_profile.py`. Filter stats are written beside the profile as `*.filter_stats.txt`.
  Because `slim_self_profile` is a `cc_binary`, passing it through the `zself_profile_filter` flag cannot create a dependency cycle with Rust rules.

- **Only the full compile is profiled.** A library is compiled twice when pipelining is on: once for metadata and once in full. The profile is of the full action. The metadata action does the same front-end work and none of the code generation.
- **A profile build is its own action.** It does not reuse the ordinary build's result, and the ordinary build does not reuse it. Profiling the same source a second time is a cache hit and returns the first profile again; change the source to take a new one.
- `-Ztime-passes` cannot be used here: it prints to the compiler's standard error, which the build reads as JSON for pipelined actions.

## Measure a change

Self-profile seconds are not the test of a fix. Measure the ordinary build on both sides with the same small source edit, several times, taking turns between the two sides so that load on the workers falls on both:

```sh
bazel build //tools/boss/engine/app:app_test --execution_log_json_file=/tmp/run.json
tools/rustc-profile/action_times.py /tmp/run.json --match engine/app
```

`execute` is the compiler's time on the worker, `queue` is the wait for a worker, and the first line adds up every action the build ran. Elapsed time and critical path are in Bazel's own last lines.

Expect to need many pairs. In the first use of these tools, 15 pairs were enough to show that the build did less work, and not enough to show a change in elapsed time, because the wait for a worker varied from 0 to 152 s per action. Count in how many pairs the fixed side was lower as well as comparing medians. The execution log does not say which worker ran an action; `--remote_grpc_log=FILE` records it, in a binary format, if you need to compare like with like.

The first use of these tools, with its numbers, is written up in [`tools/boss/docs/investigations/engine-app-compile-cost-2026-12-28.md`](../boss/docs/investigations/engine-app-compile-cost-2026-12-28.md).
