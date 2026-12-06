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

Add `--build_tests_only` to the three worker test commands in
`BOSS_CI_VERIFICATION.json`. Their target patterns and every test dependency
remain in scope; the separate build commands still build the full original
target sets. In particular, the installer payload-layout test continues to build
the payload it inspects. This avoids independently selecting unrelated
application/package targets in the test phase, matching the macOS CI script's
existing use of that flag.

The prompt renderer in `execution-runner/src/runner/prompt/ci_fix_detailed.rs`
prints captured `RequiredRun.command` values. The declaration reader is in
`merge-poller/src/queue_ci_contract.rs`; validation is in
`storage-values/src/ci_contract.rs`. There is no built-in copy of these three
mono test command strings to update. Generic Bazel examples in the prompts
inherit the developer remote configuration as before. Already captured
verification declarations retain their original command strings.

The CI step flags test parses every declared Bazel test command and requires
`--build_tests_only` before any `--` separator.

### Dropped analysis-thread caps

An earlier revision of this change added `--loading_phase_threads=2` and
`--experimental_skyframe_cpu_heavy_skykeys_thread_pool_size=2` to
`build:dev-remote` in `.bazelrc` (along with source-policy checks in
`tools/test-sandbox/dev_remote_source_test.sh`) to cap local Bazel analysis
concurrency. Those thread caps were dropped without substituting any other
global throughput or concurrency reduction (jobs, analysis or loading threads,
local resources, or remote connection limits):

- **Permanent throughput penalty for a transient incident:** Capping
  `dev-remote` analysis pools at two threads permanently slows every
  developer-remote build and test for all workers to guard against a one-off
  incident in which an infrastructure failure (remote executor disk full)
  caused roughly 30 CI-fix workers to run full verification sweeps
  simultaneously. That incident is being addressed separately by classifying
  infrastructure failures and retrying them rather than dispatching fix
  workers.
- **No local fallback observed in measurements:** The measured verification
  runs above showed zero local build or test subprocesses (no local fallback),
  so the incident's host load cannot be attributed from these runs.

## Validation of the final configuration

Both revised macOS commands returned exit 0. Comparing BEP test-summary labels
before and after showed identical sets: 17 app tests and ten installer tests.
The app command no longer selected application bundling/signing. The installer
command still built and tested its required payload but did not select the
unsigned package. These are coverage/action-selection checks, not timing
benchmarks: caches and provenance changed between runs.

Note: the earlier full non-app build with the Clippy aspect and its
two-thread CPU-heavy pool profile observation (`skyframe-evaluator-cpu-heavy-0`
and `skyframe-evaluator-cpu-heavy-1`) were recorded while the now-dropped
`.bazelrc` thread caps were active.

After dropping the `.bazelrc` thread caps and their source-policy checks and
rebasing onto `main`, the affected Bazel configuration/verification test targets
(`//tools/remote-execution/...`, `//.buildkite/steps/tests:bazel_step_flags_test`,
`//tools/test-sandbox:dev_remote_source_test`, and
`//tools/test-sandbox:linux_policy_source_test`) and `bin/checkleft run` were
re-verified.
