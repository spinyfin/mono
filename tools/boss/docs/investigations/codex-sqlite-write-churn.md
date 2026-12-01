# Codex diagnostic SQLite writes cannot currently be filtered by Boss

Codex's diagnostic WAL dominates growth in a live worker sample, but neither the installed CLI 0.169.0 nor Boss's pinned 0.160.1 exposes a supported verbosity control for that sink. `RUST_LOG=warn` still stores DEBUG and TRACE rows. Boss should keep its current launch configuration until Codex exposes a separate diagnostic database filter. This investigation adds reproducible probes; it does not reduce production writes.

## Measurement boundaries

Measurements were taken on macOS on 2026-12-01. `fs_usage -w -f filesys -t 1 <pid>` returned `'fs_usage' must be run as root...`; `sudo -n` returned `a password is required`. Consequently these are **observed file changes per second and positive file-size deltas, not filesystem operation or write syscall counts**. They cannot establish a reduction in the reported 20,000–37,000 filesystem operations per ten seconds or attribute `fseventsd` CPU.

The [sampler](../../codex-io-probe/sample.py) uses `lstat` every 50 ms on the home's SQLite files and thread-writer locks. It never opens a database, reads transcript contents, follows file symlinks, or descends into `sessions`. Multiple writes coalesce between samples. Reusing a WAL can write bytes without growing it; truncation and checkpointing prevent interpreting size deltas as total bytes written. A zero means no observed metadata change, not proof of no I/O. The probe itself performs metadata reads.

An initial 20.027-second sample of the current live worker measured:

| File                                                                   | Size growth | Growth bytes/s | Observed changes/s |
| ---------------------------------------------------------------------- | ----------: | -------------: | -----------------: |
| `logs_2.sqlite-wal`                                                    |     337,840 |       16,869.5 |              0.100 |
| `thread_history_1.sqlite-wal`                                          |      78,280 |        3,908.8 |              0.100 |
| `state_5.sqlite-wal`                                                   |      45,320 |        2,262.9 |              0.100 |
| `queue_1.sqlite-wal`                                                   |           0 |              0 |                  0 |
| Database files, shared-memory files, goals/memories WALs, writer locks |           0 |              0 |                  0 |

Diagnostic logs account for 73.2% of the observed WAL growth in that sample. This is a snapshot of one active worker, not a workload-normalized fleet estimate.

A second 30.003-second live sample using the committed sampler saw `logs_2.sqlite` grow 577,536 bytes (19,249.6 bytes/s), while its WAL changed three times (0.100/s) **without growing**. State and thread-history WALs grew 103,000 and 90,640 bytes (3,433.0 and 3,021.1 bytes/s), with 0.100 and 0.200 observed changes/s. All other sampled files were unchanged. This is concrete evidence of why a reused WAL's size cannot count its writes.

## Supported controls and why they do not solve this

The installed `codex --help`, `codex debug --help`, and `codex app-server --help` expose TOML overrides and strict config validation, but no diagnostic SQLite filter flag. Version-specific upstream sources explain the behavior:

| Candidate                              | Actual behavior                                                                                                                          |
| -------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `RUST_LOG=warn`                        | Filters the optional TUI text log. SQLite uses an independent hard-coded filter.                                                         |
| `log_dir`                              | An explicit setting enables the text log and routes diagnostic SQLite there. It does not disable SQLite or reduce its verbosity.         |
| `sqlite_home`                          | Changes database placement; it is not a write control.                                                                                   |
| `features.sqlite=false`                | Compatibility name marked `Stage::Removed`; not a supported way to disable current state persistence.                                    |
| Queue size, batch size, flush interval | Internal Rust `LogSinkQueueConfig` defaults, not exposed config/env/CLI controls. Larger batching would not remove the events at source. |

Sources: [0.169.0 schema](https://github.com/openai/codex/blob/rust-v0.169.0/codex-rs/core/config.schema.json), [TUI logging setup](https://github.com/openai/codex/blob/rust-v0.169.0/codex-rs/tui/src/startup_orchestration.rs#L908-L990), [SQLite filter and batching](https://github.com/openai/codex/blob/rust-v0.169.0/codex-rs/state/src/log_db.rs#L59-L115), [removed SQLite feature](https://github.com/openai/codex/blob/rust-v0.169.0/codex-rs/features/src/lib.rs#L1443-L1448). The pinned release has the [same independent layer wiring](https://github.com/openai/codex/blob/rust-v0.160.1/codex-rs/tui/src/startup_orchestration.rs#L789-L856) and [TRACE-default database filter](https://github.com/openai/codex/blob/rust-v0.160.1/codex-rs/state/src/log_db.rs#L56-L90).

The database filter suppresses SQLx events to avoid recursive logging and limits some noisy targets, but defaults to TRACE for other targets. It is applied per layer; the text log's environment filter does not constrain it. Setting `RUST_LOG` in Boss would therefore promise a reduction it cannot deliver. Setting `log_dir` would add a second sink. Making the log path unwritable would deliberately exercise an error path, not provide supported logging configuration.

An isolated installed-CLI invocation of `codex app-server --strict-config --print-startup-config -c 'sqlite_log_level="warn"'` exited 1 with `unknown configuration field sqlite_log_level in -c/--config override`. The proposed key below cannot be added to Boss today.

## Repeatable before/after comparison

The [comparison harness](../../codex-io-probe/compare.py) runs the real TUI with Boss's `--strict-config --no-alt-screen -a never` launch posture, a fresh `HOME` and `CODEX_HOME`, fake credentials, a trusted empty workspace, and a loopback model endpoint. Every run submits `Reply with OK.`; the endpoint returns the same HTTP 401 error. The only intended difference within each pair is unset `RUST_LOG` versus `RUST_LOG=warn`. Each observation lasts 30 seconds, including startup, and the harness then stops its own process. It records the error in both the terminal and the unmodified rollout, and queries log levels only after that process exits.

This is an error/startup workload used to verify the logging control, not a simulation of seventeen workers performing builds. No Boss engine or installed app is launched. No existing home, database, or transcript is modified, and no real credentials are used. Artifacts remain in the printed temporary directory.

Three pairs on 0.169.0 produced the following means. Both variants made exactly two loopback requests per run. The columns labelled changes/s are coalesced metadata observations; they are not operations/s.

| File                          | Default changes/s | Warn changes/s | Default growth bytes/s | Warn growth bytes/s |
| ----------------------------- | ----------------: | -------------: | ---------------------: | ------------------: |
| `logs_2.sqlite-wal`           |            0.0666 |         0.0666 |                8,003.9 |             8,053.8 |
| `state_5.sqlite-wal`          |            0.2331 |         0.2554 |               17,012.7 |            16,564.0 |
| `thread_history_1.sqlite-wal` |            0.1332 |         0.1222 |                5,900.3 |             5,903.4 |
| `queue_1.sqlite-wal`          |            0.0444 |         0.0444 |                1,373.0 |             1,373.7 |

Every one of those six runs persisted **176 DEBUG, 66 TRACE and 24 INFO rows**, plus four or five WARN rows. Default diagnostic WAL growth per run was 238,992 / 243,112 / 238,992 bytes; warn growth was 243,112 / 238,992 / 243,112 bytes. There is no diagnostic write reduction: the slight variation is consistent with the extra warning and scheduling, not a functioning level filter. State initialization dominates this short error workload, unlike the already-running worker sample.

One pair on the Bazel-pinned 0.160.1 binary also retained exactly **159 DEBUG, 54 TRACE and 19 INFO rows** in both runs, plus eight versus seven WARN rows:

| File                          | Default changes/s | Warn changes/s | Default growth bytes/s | Warn growth bytes/s |
| ----------------------------- | ----------------: | -------------: | ---------------------: | ------------------: |
| `logs_2.sqlite-wal`           |            0.1000 |         0.0667 |                7,001.7 |             6,866.2 |
| `state_5.sqlite-wal`          |            0.6663 |         0.2000 |               72,477.8 |            72,497.3 |
| `thread_history_1.sqlite-wal` |            0.1666 |         0.1666 |               10,570.6 |            10,573.4 |
| `queue_1.sqlite-wal`          |            0.0333 |         0.0333 |                2,746.4 |             2,747.1 |

All eight recorded runs reached the same intentional failure in both terminal and rollout, then were stopped by the harness with SIGTERM (child exit status -15); both comparison commands exited 0. The large difference in observed state changes despite identical 2,175,392-byte growth on the pinned binary illustrates sampling coalescence, not fewer state writes. No successful production optimization is claimed by these before/after numbers.

## Boss consumers and failure capture

Repository searches for `logs_2`, `state_5`, `queue_1`, and `thread_history` found no Boss readers. References to `boss-codex-homes` concern provisioning, lifecycle retention, and transcript-path compatibility. In the driver, the home supplies auth snapshots, config, guard attestations/traces, initial-prompt artifacts, and the `sessions` link; Boss does not obtain failure reasons or cost data from these SQLite databases.

[`CodexRolloutProgressSession`](../../engine/driver/src/codex/progress.rs) maps `task_complete.error` into a notification and `StopReason::Other`, preserving the failure message through `rollout_task_complete_error_message`. Transcript rendering also displays that error. [`provision_durable_sessions`](../../engine/driver/src/transcript_store.rs) owns the durable sessions link. Those production paths and all rollout location, format, verbosity, and flushing settings remain unchanged. Codex itself still needs state/thread-history/queue storage even though Boss does not read it, so disabling all SQLite storage would be the wrong scope.

## Smallest upstream-compatible option

Request an **opt-in diagnostic SQLite event-level cap** in upstream Codex, exposed in its config schema and applied to the SQLite logging layer in both the TUI and app-server. A proposed name such as `sqlite_log_level = "warn"` is a design suggestion, **not a currently valid setting**. Keep the existing default for other users. Preserve SQLx exclusions and span context while filtering events before they enter the SQLite queue. WARN and ERROR events should continue to use the same per-run diagnostic database, so startup and runtime failures remain inspectable without adding another log sink.

Upstream validation should prove that INFO/DEBUG/TRACE events no longer enqueue database writes under the cap, WARN/ERROR and their thread association survive, and model output, rollout events, cost accounting, and failure payloads do not change. After a released CLI supports it, Boss can set the cap in `render_config_toml`, qualify it on the pinned CLI, and rerun this comparison plus an active streaming workload. That is a small configuration change in Boss after an upstream capability exists; a binary fork, database deletion, home relocation, or transcript change is unnecessary.

## Keychain side observation

A separate 20-second process sample (65 process-table observations) repeatedly caught `/usr/bin/security` with direct parent `bk`, then Python, zsh, and a Codex worker. For example, security PID 11764 belonged to bk PID 11716; later security PID 16299 belonged to bk PID 16261, under the same Python/zsh/Codex ancestry. Only executable names and parent IDs were collected, not credential arguments or outputs. This identifies Buildkite CLI calls from a worker as one repeated keychain source. It does not show that every bk call rereads credentials, account for all 5,000–6,600 reported operations per ten seconds, or establish Codex itself as the caller. Boss's Codex auth provisioning copies an auth file and does not call `security`.

## Reproduction

From this checkout, use absolute home/binary paths:

```sh
bazel run //tools/boss/codex-io-probe:sample -- --home /absolute/run/codex-home --seconds 30
bazel run //tools/boss/codex-io-probe:compare -- --codex /absolute/path/to/codex --pairs 3 --seconds 30
bazel test --remote_download_outputs=minimal //tools/boss/codex-io-probe:sample_test
```

For true syscall counts, the repo owner can run `sudo fs_usage -w -f filesys -t 30 <codex-pid>` during the same workload. Attribute writes by path and operation, keeping reads, locks, and fsync separate; do not compare those counts directly to this sampler's coalesced metadata changes. Sampling an isolated CLI is sufficient here. If engine integration needs exercising later, use `env -u BOSS_EVENTS_SOCKET bazel run //tools/boss/engine/core:engine -- --socket-path /tmp/boss-test-$(uuidgen).sock`, never the installed app or production engine.
