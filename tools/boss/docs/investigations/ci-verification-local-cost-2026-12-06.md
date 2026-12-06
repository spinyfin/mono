# Local cost of remote CI verification

The developer remote configuration already selects `TestRunner=remote,local`.
Adding `--config=remote-tests` would replace that with remote-only execution;
it would not move the ordinary tests from the laptop to workers. The measured
verification runs below had **zero local build or test subprocesses**.

Remote actions still require a local Bazel server to load packages, analyze
targets, check inputs, create runfiles and manifests, and transfer inputs and
selected outputs. Many simultaneous workspaces multiply this cost.

## Measurements

On December 6, 2026, each original test command from
`BOSS_CI_VERIFICATION.json` ran once, sequentially in one existing macOS
workspace based on commit `7daba2fe`:

```sh
bazel test --test_output=errors --keep_going -- //... -//tools/boss/app-macos/... -//tools/boss/installer/...
bazel test --test_output=errors //tools/boss/app-macos/...
bazel test --test_output=errors //tools/boss/installer/...
```

Each invocation additionally recorded `--execution_log_json_file`, `--profile`
and `--build_event_json_file` to distinct files. The server PID from
`bazel info server_pid` was sampled every two seconds with
`ps -p PID -o pid=,rss=,%cpu=,time=`. No cache was disabled or cleared. This is an incremental
workspace measurement, not a cold-build benchmark. Later commands reuse the
earlier commands' analysis and artifacts.

Counts below are subprocesses from the execution log. Test counts exclude
Bazel's separate XML-generation subprocesses and include individual shards.
Cache hits are reported separately from actual remote executions; a cache hit
does not identify where the original cached result executed.

| Command                       | Test executions remote / local | Test cache hits disk / remote | Build executions remote / local | Build cache hits disk / remote | Internal actions |
| ----------------------------- | -----------------------------: | ----------------------------: | ------------------------------: | -----------------------------: | ---------------: |
| mono/bazel-build-test         |                        120 / 0 |                       252 / 8 |                           6 / 0 |                      1,376 / 0 |            1,300 |
| mono/mac-app-build: app       |                          1 / 0 |                        16 / 0 |                           5 / 0 |                        191 / 0 |               97 |
| mono/mac-app-build: installer |                          3 / 0 |                         7 / 0 |                           5 / 0 |                          0 / 0 |               27 |

Additional XML spawns: mono had 118 remote executions, 250 disk hits and 12
remote cache hits; app had one remote execution and 16 disk hits; installer
had ten disk hits. There were no local XML spawns either. The Bazel summaries
reported respectively `244 remote`, `7 remote` and `8 remote` processes.
There is no fallback to classify in these invocations: neither a no-remote tag,
an unsupported remote action, nor a remote execution failure caused a local
spawn. Repository-rule subprocesses and internal actions are not included in
the subprocess execution log's remote/local counts.

| Command                       | Bazel wall seconds | Bazel CPU seconds | Analysis seconds | Configured targets, including aspects | Peak server RSS GiB |
| ----------------------------- | -----------------: | ----------------: | ---------------: | ------------------------------------: | ------------------: |
| mono/bazel-build-test         |            231.566 |            76.020 |           46.874 |                               103,418 |                4.68 |
| mono/mac-app-build: app       |            227.008 |            17.148 |            2.348 |                                 6,820 |                3.53 |
| mono/mac-app-build: installer |             87.083 |             8.529 |            0.113 |                                    31 |                1.42 |

Wall, CPU, analysis and target counts come from BEP `buildMetrics`; RSS is the
maximum sampled resident memory, not an incremental allocation or a heap size.
Analysis overlaps execution in this Bazel configuration. The mono profile's
one-second Bazel CPU gauge peaked at 3.25 cores, and the two-second `ps` samples
peaked at 394%. Its GC events totaled 6.118 seconds. These figures identify
substantial local analysis/server overhead even with remote subprocesses.
Thirty servers at the mono run's peak would demand about 140 GiB of resident
memory on a 64 GiB machine; this is an extrapolation, not a simultaneous
measurement of thirty processes.

All runs resolved `--remote_download_outputs=minimal`. Summed profile spans
for `remote output download` were 27.379, 0.152 and 0.402 seconds respectively;
parallel spans are not wall time or CPU time. Artifact-size metrics describe
logical outputs and must not be presented as downloaded bytes. System network
and CPU counters include other workloads and cannot attribute traffic or
XProtect activity to this invocation. No historical per-process recording of
the earlier 140–166 load event or scanner trace was available here, so these
runs establish current costs, not an exact reconstruction of that incident.
A unified-log query for XProtect/XProtectService events mentioning this exact
workspace or its output-base path returned zero matches during the measurement
window; path-private or unlogged scans would not be visible to that query.

Swift compilation, Boss bundling/signing, payload staging and pkgbuild actions
were remote or cache hits. The app command finished all 17 tests before
continuing to bundle/sign Boss; the installer command finished all ten tests
while also building the unsigned package. Local repository evaluation remains
possible even when these build actions are remote: the profiles contain
repository `execute` calls, and Swift package discovery is an analysis-time
repository operation. There is no measured basis to attribute this run's local
CPU to a local Swift compiler, Xcode build, or XProtect scan.

The mono run returned exit 3: 287 of 288 test targets passed;
`//tools/boss/engine/core:bg_coordinator_e2e_test` failed in
`user_description_edit_supersedes_an_in_flight_turn`, expecting
`GatekeeperSupersededByOperator` but receiving `WorkerTierDenied` with
`BackgroundEventRequired`. This happened on the unmodified base, before any
file edits. An isolated rerun subsequently passed all eight tests (exit 0).
This is an unrelated, intermittent base failure; the runtime authorization
response is outside the Bazel configuration change. Both macOS test commands
returned exit 0.

## Changes

Bound both `dev-remote` analysis pools to two threads each instead of the
host-sized automatic pools. Bazel 9's CPU-heavy pool defaults to `HOST_CPUS`
independently of `--loading_phase_threads` (see the pinned version's
[AnalysisOptions](https://github.com/bazelbuild/bazel/blob/9.3.3/src/main/java/com/google/devtools/build/lib/analysis/AnalysisOptions.java#L113-L132)).
Setting only `--loading_phase_threads=2` was insufficient: the validation
build's profile still recorded eight CPU-heavy evaluator threads running
Starlark and an eight-core Bazel CPU peak. The additional
`--experimental_skyframe_cpu_heavy_skykeys_thread_pool_size=2` controls that
pool. This targets the largest measured local CPU phase and reduces
competition among concurrent workspaces. It does not cap total
JVM CPU or heap, serialize all workspaces, or promise a particular host load.
Remote action concurrency remains controlled by `--jobs=200`. CI uses its own
remote configuration and retains its existing analysis parallelism.
An individual workspace's analysis can take longer under the cap. A concurrent
thirty-workspace load test was not performed on the owner's laptop.

Add `--build_tests_only` to the three worker test commands. Their target
patterns and every test dependency remain in scope; the separate build
commands still build the full original target sets. In particular, the
installer payload-layout test continues to build the payload it inspects.
This avoids independently selecting unrelated application/package targets in
the test phase, matching the macOS CI script's existing use of that flag.

The prompt renderer in `execution-runner/src/runner/prompt/ci_fix_detailed.rs`
prints captured `RequiredRun.command` values. The declaration reader is in
`merge-poller/src/queue_ci_contract.rs`; validation is in
`storage-values/src/ci_contract.rs`. There is no built-in copy of these three
mono test command strings to update. Generic Bazel examples in the prompts
inherit the developer remote configuration as before. Already captured
verification declarations retain their original command strings.

The developer-remote source policy test guards the bounded analysis pool;
the CI step flags test parses every declared Bazel test command and requires
`--build_tests_only` before any `--` separator.

## Validation of the final configuration

The full non-app build with the Clippy aspect passed with both limits active:

```sh
bazel build --remote_download_outputs=minimal --config=ci-strip --compilation_mode=fastbuild --@rules_rust//rust/settings:pipelined_compilation=true --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks -- //... -//tools/boss/app-macos/... -//tools/boss/installer/...
```

Its profile recorded Starlark work on exactly
`skyframe-evaluator-cpu-heavy-0` and `skyframe-evaluator-cpu-heavy-1`, compared
with eight distinct CPU-heavy threads in the earlier build with only the
loading-thread limit. The final command's canonical BEP options recorded both
pool limits as 2 and `jobs` as 200. Its one-second Bazel CPU gauge peaked at
3.59 cores (the whole JVM, including other pools and GC); BEP recorded 28.980
CPU seconds and 33.778 analysis seconds. These incremental builds have different
cache histories and are not a controlled wall-time speedup comparison. The
final profile separately recorded 126.577 seconds waiting for the preceding
installer command; that is not analysis time.

Both revised macOS commands returned exit 0. Comparing BEP test-summary labels
before and after showed identical sets: 17 app tests and ten installer tests.
The app command no longer selected application bundling/signing. The installer
command still built and tested its required payload but did not select the
unsigned package. These are coverage/action-selection checks, not timing
benchmarks: caches and provenance changed between runs. The full mono test
sweep was not repeated.
