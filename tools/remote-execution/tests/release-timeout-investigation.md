# Release test timeout investigation

## Original evidence

[Build 40383](https://buildkite.com/flunge/mono/builds/40383), commit
`3580a1b373891c0a5b888667e463ee581f2f1038` from
[PR #5401](https://github.com/spinyfin/mono/pull/5401): the original macOS job
`01a2a2b7-7cfd-4f10-bbcc-4229181dc428` on `rascal-1` reports
`release_test TIMEOUT in 64.3s`. Its log contains only the test summary and
the agent-local `test.log` path; its artifact upload selects execution logs,
not test logs. The manual retry, job `01a2a2ba-424c-40ec-b63b-b7a282181f67`
on `gravitas-1`, reports `PASSED in 20.6s` at the same commit. Both numbers
were checked against the job logs. They do not identify a stalled case.

## Wait inventory

Audited `release_test.py` and all seven imported test modules at baseline
`9b1644a8`, including the merged ephemeral-worker tests. The table groups
ordinary filesystem operations by their fixture helpers; every case also
does Python imports, output writes, temporary-directory creation and cleanup.
Those operations can wait on the host filesystem or output pipe, but none
intentionally waits for another process to produce a regular fixture file.

| Module / entry point                                                                                                              | Real wait or I/O                                                                                                                                          | Bound / isolation                                                                                                                                                                                                                                               |
| --------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `release_test`: `package`, `staged_release`, `transaction`, `linux_transaction`, deployment/recovery/rollback cases               | Bundle creation, compression, checksums, unpacking, config/state reads and writes, copying, renaming, directory traversal/deletion, snapshot verification | Temporary trees and declared runfiles; no real service or network. Scheduler fixtures immediately drain actions and return scripted workers.                                                                                                                    |
| `release_test`: `test_release_script_rejects_untrusted_builds`, `test_selection_handles_manual_unchanged_changed_and_diff_errors` | `subprocess.run` / captured pipes for Bash, fixture git and Buildkite commands, and the offline pipeline-policy Python child                              | No subprocess timeout; fixture commands have finite scripts. No real GitHub or deployment command.                                                                                                                                                              |
| `release_test`: launchd stop/start/recovery and launchdaemon-network comparison cases                                             | Production polling, process and cleanup paths are called                                                                                                  | `subprocess.run`, sleeps, launchctl, verification and input replaced by scripted adapters; no real launchd, sockets or waits.                                                                                                                                   |
| `local_network_test.LocalNetworkTests`                                                                                            | Fixture plist/output-file I/O                                                                                                                             | DNS, launchctl, grant verification, user input and sleeps mocked, including the never-exits probe and failed cleanup cases.                                                                                                                                     |
| `local_network_test.IdentityTests`                                                                                                | Small synthetic Mach-O reads/writes; isolated directory scans and copied comparison scripts                                                               | Signature/UUID command responses mocked. `test_documented_comparison_staging_imports_identity_comparison` runs one real Python import child with captured pipes and no timeout.                                                                                 |
| `local_network_scan_test`                                                                                                         | `lstat`, `scandir`, symlinks, candidate reads and temporary-tree cleanup                                                                                  | Small synthetic trees; directory links not followed; no scan of a real home/build tree. No locks, subprocesses or sockets.                                                                                                                                      |
| `developer_tools_test`                                                                                                            | Production measurement, probe and rollout paths are called                                                                                                | Scripted samples, injected clock/sleep/batch function and mocked subprocess/transport. No real CPU sampling interval, probe or network wait.                                                                                                                    |
| `hub_release_test`: bundle/install helpers, `FakeHubRuntime`, `_hub_inst`, startup/recovery/health cases                          | Files, manifests, tar archives, state, alerts, rename/delete, locks                                                                                       | Fake runtime, scheduler, HTTP status, probe, statvfs and clock/sleep adapters. `fleet.lock` conflict uses `LOCK_NB`; no live HTTP request.                                                                                                                      |
| `hub_release_test`: `test_pipeline_has_independent_hub_approval_and_deploy_steps`                                                 | Two Bash rejection subprocesses                                                                                                                           | Finite scripts, captured pipes, no subprocess timeout.                                                                                                                                                                                                          |
| `hub_release_test`: `_fake_systemd`, the two `test_stopping_a_hub_that_*` cases                                                   | Real Python fake systemctl/hub children; `ps` for the fixture PID; captured subprocess pipes; ready-file polling; SIGTERM/SIGKILL and process-exit checks | Fake hub sleeps 600s until signalled; ready-file loop 10s; kill loop 100 × 50ms; `_process_gone` 5s. Parent systemctl/ps subprocess calls themselves are unbounded. Only exact fixture PIDs are examined/killed.                                                |
| `worker_policy_test`: automatic-worker, hub-release and fleet lock cases                                                          | `flock`, file I/O                                                                                                                                         | Contention rejection uses `LOCK_NB`. `test_worker_deploy_waits_for_hub_fleet_lock_without_burning_failure` uses two blocking fleet-lock acquisitions, released by threads after 50ms; both joins are unbounded.                                                 |
| `worker_policy_test.test_installed_version_handles_imported_and_fails_closed`                                                     | Real Python subprocess for the missing-state fixture                                                                                                      | The SSH adapter executes only the local Python snippet; captured pipes, no subprocess timeout. Other remote calls are in-process fixtures.                                                                                                                      |
| `log_rotation_test`: rotation/history/migration tests                                                                             | Regular log-file reads/writes/renames/deletes and migration `fsync`; FIFO creation and validation                                                         | Temporary trees. Disk-full and failed migration injected as exceptions.                                                                                                                                                                                         |
| `LogWriterTests.test_open_stdout_and_stderr_continue_across_rotations_and_logger_restart`                                         | Two real logger children, readiness file/lock probes, FIFO writes, signal/communicate                                                                     | Readiness poll 5s with 10ms sleeps; communicate/cleanup 5s. FIFO descriptors opened RDWR/nonblocking then made blocking; their small writes have no timeout.                                                                                                    |
| `LogWriterTests.test_consume_drains_pipe_and_rate_limits_syslog_on_write_errors`                                                  | Main-thread consumer plus driver thread; consumer lock, blocking ready lock, `select`, FIFO reads/writes, event and signal                                | Consumer `select` 250ms; driver readiness nominally 5s, event wait 5s, join 5s, sleeps 10/20/50ms. **The patched `time.monotonic` also freezes the driver's readiness deadline.** FIFO writes and consumer lifetime are unbounded; driver ends it with SIGTERM. |
| `LogReleaseMixin.test_logger_start_retries_exit_5_waits_for_real_consumer_and_fails_without_one`                                  | Real logger child after fake launchctl; ready-lock polling; write-only FIFO open/write; signal and communicate                                            | Readiness 100 × 100ms; cleanup communicate 5s. Write-only FIFO open can block if its reader exits after the liveness assertion. Missing-consumer branch mocks sleep.                                                                                            |
| `LogReleaseMixin.test_running_worker_with_unloaded_logger_is_detected_and_repaired`                                               | Real logger child during recovery; readiness checks and cleanup                                                                                           | Same 10s readiness polling and 5s communicate cleanup; missing-consumer branch mocks sleep.                                                                                                                                                                     |
| `ephemeral_workers_test`                                                                                                          | Inventory/config/manifest/bundle/state I/O                                                                                                                | Scheduler, transport, runtime, probe, status getter and sleeps replaced; no real Spot worker, socket, subprocess or waiting interval.                                                                                                                           |

No live network tests or CI-host access were used.

## Controlled probes

Each probe ran through a temporary `size = "small"` Bazel test containing
the real imported cases and their existing fixtures. The common command was
`bazel test //tools/remote-execution:release_wait_probe --strategy=TestRunner=local --test_arg=SCENARIO --test_output=errors`.
The probe target was removed after the investigation; these are experiments,
not additional always-failing CI targets. No cache flags or timeouts changed.

| Scenario                           | Injected ordering                                                                               | Observed result                                                                                                                                                                                                                                                             |
| ---------------------------------- | ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `systemctl-stalled`                | Replace only the fake systemctl script with a Python child sleeping 120s                        | Bazel TIMEOUT at 60.2s, exit 3. At 50.006s the job-style output names `test_stopping_a_hub_that_honours_sigterm_does_not_escalate`, reports load `13.89,8.38,7.91`, and shows the main thread in subprocess communication.                                                  |
| `logger-never-ready`               | Replace only the fixture logger child with a sleeping child                                     | Readiness assertion fails at 5.006s, Bazel exit 3; cleanup terminates the child. No target timeout.                                                                                                                                                                         |
| `fleet-lock`                       | Delay the existing lock-release thread by 2s on each acquisition                                | Pass, 4.024s, exit 0.                                                                                                                                                                                                                                                       |
| `ready-lock`                       | Hold the consumer's ready lock for 2s, then release it from a thread                            | Pass, 5.389s, exit 0.                                                                                                                                                                                                                                                       |
| `coalesced-writes`                 | Delay the first consumer select by 200ms, letting driver writes combine                         | Pass, 5.400s, exit 0. The event wait expires, but the original assertions still pass.                                                                                                                                                                                       |
| `fifo-reader-exits` (before check) | Terminate the exact fixture logger after readiness, before its liveness assertion               | Assertion fails at 0.473s, exit 3.                                                                                                                                                                                                                                          |
| `fifo-reader-exits` (after check)  | Terminate that logger immediately before the write-only FIFO open, after the liveness assertion | Bazel TIMEOUT at 60.3s, exit 3. At 50.005s the dump names the logger-start case and shows `Path.open` blocked in the FIFO open.                                                                                                                                             |
| `slow-files`                       | Add 1ms before each `Path.open`, retaining all original assertions                              | Bazel TIMEOUT at 60.1s, exit 3, with 143 completed cases. At 50.006s the current case had run only 0.282s; subsequent finishes continued. The five slowest completed cases took 5.983, 4.576, 4.147, 3.278 and 2.817s. This reproduces a slow suite without one stuck case. |

The logger-exit ordering is a reproduced fixture defect, fixed by opening its
write-only FIFO with `O_NONBLOCK`. No reader now yields `ENXIO` immediately;
the test still fails if its consumer disappears. The new
`LogWriterTests.test_fifo_writer_reports_reader_exit_instead_of_waiting_forever`
regression closes the reader before the open and exercises the helper in a
child process. With the original blocking open, the regression failed with
`TimeoutExpired` after 5.007s (Bazel exit 3); with the nonblocking open, it
passes (exit 0). The parent kills/reaps a stuck regression child.

Neither the injected reader exit nor the injected systemctl sleep establishes
what happened on `rascal-1`. No production release behaviour was changed.

## Timing and validation

All measurements used the same local 12-CPU arm64 Mac, Bazel's existing caches
and the hermetic test wrapper. No CI agent was accessed or changed.
The table reports unittest suite time. Bazel's generated XML reports whole
target seconds: **21/21/21 before, 21/21/21 with diagnostics only**, and
**25/25/25** in the later final run including the FIFO regression.

| Measurement                                                                        | Before / diagnostics off           | After / diagnostics on                                                           |
| ---------------------------------------------------------------------------------- | ---------------------------------- | -------------------------------------------------------------------------------- |
| Full target, three local runs (`--runs_per_test=3`)                                | 215 cases: 19.634, 19.831, 19.839s | With diagnostics only, 215 cases: 20.039, 20.478, 20.480s                        |
| Final target, including FIFO regression, three local runs                          | —                                  | 216 cases: 24.590, 24.609, 24.615s; all pass                                     |
| Paired run, identical 216-case suite and fixtures within one Bazel action          | 20.963s                            | 20.540s (-0.423s / -2.0%); both pass                                             |
| Alternating empty-case control, 10 pairs of 215 cases, flushed file output, median | 1.930ms                            | 4.985ms (+3.055ms / +158% for the empty harness, 0.015% of a 20.540s real suite) |

The paired measurement used the ordinary unittest runner followed by the
timing runner, keeping both suites in one action under the unchanged 60s
limit. The empty-case control includes watchdog thread creation/cancellation
and all start/finish output. It does not measure import overhead. Separate
full-suite runs varied more than the isolated diagnostic cost; their median
increase is not evidence that the runner itself adds seconds. The paired
decrease is likewise not evidence of a speed improvement.

`bazel test //tools/remote-execution:release_test //tools/remote-execution:release_test_runner_test --strategy=TestRunner=local --runs_per_test=3 --test_output=errors`
passed (exit 0). The runner regression reads a live child pipe, confirms the
active case and both main/background thread stacks despite redirected stderr
and a frozen clock, then kills the still-stalled child. Separate regressions
check cleanup is included in timing and a failing case still exits nonzero.

The bounded-load probe used **two child processes**, one CPU arithmetic loop
and one disk writer repeatedly overwriting/fsyncing a 64KiB file with 5ms
pauses. Each had a 40s lifetime; both were terminated and reaped when the suite
finished. This respects the shared-machine limit instead of saturating all
CPUs or growing files. That is one CPU loop on a 12-CPU host plus one paced
64KiB writer; it does not saturate CPU or disk. A separate slow-files probe
injected a delay into `Path.open`, which shows artificial suite slowness rather
than host contention. The per-case comparison under heavy CPU and disk load
was not performed, so behaviour under real host contention remains unmeasured.
The unchanged 216-case suite passed in **20.954s**
(exit 0), versus **20.540s** in the paired normal run (+0.414s / +2.0%).
Per-case medians for cases over 10ms increased 1.3%; four cases increased by
over 100ms. There was no stuck case and no uniform multi-fold slowdown.

| Case (suffix)                                                                     | Normal seconds | Bounded CPU + disk load seconds |
| --------------------------------------------------------------------------------- | -------------: | ------------------------------: |
| `test_stopping_a_hub_that_ignores_sigterm_during_startup_escalates_promptly`      |          1.847 |                           1.644 |
| `test_recover_pending_clears_committed_bootstrap_deploy_without_rolling_back`     |          0.296 |                           1.199 |
| `test_recover_pending_preserves_loaded_service_on_scheduler_errors`               |          0.210 |                           0.841 |
| `test_failed_deploy_preserves_previous_rollback_target_and_owns_failed_artifacts` |          0.891 |                           0.799 |
| `test_selection_handles_manual_unchanged_changed_and_diff_errors`                 |          0.597 |                           0.630 |

## Reading the next timeout

`RELEASE_TEST_TIMING start` is flushed before setup; `finish` is flushed after
teardown and cleanup, including failed cases. A start without a finish names
the in-progress case. At 50s a one-shot `stacks_begin` / `stacks_end` block
prints all Python thread stacks, load averages (1/5/15 minutes), CPU count,
suite elapsed time, the active test id and its elapsed time. The watchdog
captures the real monotonic clock and output stream before tests can mock or
redirect them. It does not stop or pass a test and is cancelled on completion.

One long case plus a blocking stack suggests a specific wait; many inflated
finish durations with high host load suggests host slowness. Load alone is not
proof of causality. A dump between cases can also identify module import or
class-fixture work. A native extension holding the GIL can delay the Python
watchdog; the shared macOS test wrapper's native stack capture remains useful.

NativeLink build and verification now use `--test_output=errors`, so Bazel
copies the timed-out `test.log` into the retained Buildkite job log. The
controlled systemctl timeout exercised that exact output mode and visibly
included the marker, active case and stacks before the timeout summary.
