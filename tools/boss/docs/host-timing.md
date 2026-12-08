# Host Timing and Paired-Clock Suspension Sampling

Boss measures host suspension time using paired monotonic OS clocks rather than inferring sleep from wall-clock gaps or requiring an app-side power-management hook.

> **Current status:** Collection, durable capture, and execution-duration reporting. The sampler runs inside the engine lifecycle (`startup`, periodic ticks, execution start/end, orderly `shutdown`), logs structured diagnostics, and persists sessions, samples, suspension brackets, and engine-availability bounds to `work-db`. `boss cost rows` projects those rows onto completed executions and reports corrected statistics, coverage, and per-execution bounds. Coverage starts at `metadata.host_timing_since`; history before that stamp is unknown, not zero. Turn overlap and operational worker/sweep policy are separate consumers.

## Execution-duration projection

The report reads execution boundaries and timing evidence in one database snapshot, matching the execution host (`NULL` uses the ledger's existing `local` convention). Raw wall duration remains visible. Sleep-excluded statistics accept only fully covered, continuous samples whose correction bounds differ by at most 1,000 ms, matching the second-granularity execution timestamps. A corrected zero is a measured sample; missing evidence is not.

The separate “Wall, excluding sleep and engine downtime” statistic is diagnostic: detached workers can keep working while the engine is unavailable. It subtracts the union of sleep and confirmed unavailability, never both sums independently. Crash intervals provide possible downtime bounds and withhold a point correction. Bounds include potentially suspended time in uncovered gaps. Reboot, clock resets, epoch jumps, and overlapping clock brackets withhold epoch corrections; reaching a bounded ledger query's 10,000-row cap withholds corrections and bounds rather than silently trusting a truncated scan.

The JSON duration section carries `wall_excl_host_sleep`, `wall_excl_sleep_and_engine_down`, `host_timing_since_epoch_s`, and per-execution `timing` diagnostics. The sleep statistic uses a new wire key so older clients ignore it rather than trying to decode a new metric in their reserved `wall_excl_sleep` field. Each group carries its own corrected statistics and measured/eligible counts. Diagnostics expose quality, covered/uncovered milliseconds, correction bounds and resolution, plus engine-unavailable bounds before overlap union. These bounds describe ledger uncertainty at the recorded execution timestamps, not subsecond precision of those timestamps.

## Architecture and crate boundary

- **`tools/boss/engine/host-suspension` (`boss-host-suspension`)** — pure, synchronous leaf crate owning:
  - `HostIdentity` (`host_id`, optional physical `machine_id`, per-boot `boot_id`)
  - `HostClockSample` (bracketed wall-epoch anchor, continuous/awake nanosecond counters, explicit units, read-bracket uncertainty)
  - `HostClock` trait, `FakeHostClock`, `UnsupportedHostClock`, shared Unix `clock_gettime` bracket reader (`posix`), and OS adapters (`macos::MacosHostClock`, `linux::LinuxHostClock`)
  - `evaluate_bracket` and `SampleBracket` / `BracketDiscontinuity` / `EpochDiscontinuity`
  - `bounded_suspension_overlap` and `SuspensionOverlap` / `SleepOverlapTruth`
  - `HostClockSampler` (pure state machine tracking consecutive brackets and diagnostics)
- **`tools/boss/engine/spoke/src/main.rs` (`boss-spoke`)** — reuses `boss-host-suspension` via `platform_clock_for_host` for its boot identity and paired-clock `Stamp` readings.
- **`tools/boss/engine/work-db/src/host_timing.rs` (`boss_work_db`)** — additive ledger (`engine_host_sessions`, `host_clock_samples`, `host_suspension_brackets`, `engine_availability_intervals`) with bounded indexed window reads (hard cap 10,000 rows). Independent UTC migration `20261206_0408_host_timing`. Persist never fabricates crash or sleep edges that were not observed.
- **`tools/boss/engine/core/src/host_timing.rs` (`boss_engine_runtime::host_timing`)** — engine caller wired into `tools/boss/engine/app/src/app/server.rs`:
  - Captures an initial sample synchronously on startup and opens a live `engine_host_sessions` row (serialized under one runtime lock so sampling, persistence, and durable `last_sample_id` updates never interleave). Durable brackets are evaluated against the last successfully persisted sample, not a failed in-memory reading. If opening the first session fails transiently, later successful samples retry using the first successfully read sample as the startup/availability anchor and persist the later reading without a bracket so the gap stays explicitly unbracketed.
  - Runs a periodic loop via `boss_task_scope::spawn` (default 15 s; optional `BOSS_HOST_TIMING_INTERVAL_SECONDS` override clamped to `1..=3600`, `MissedTickBehavior::Skip`).
  - Subscribes to `ExecutionStatusChanged { status: "running" }` and `ExecutionTerminal` via a lossless, non-coalescing `EventBus::subscribe_unbounded` tap _before_ the startup live-execution query, so bursts or rapid status transitions cannot drop or overwrite boundary samples and executions that reach `running` during session open are queued. Progression runs publish `ExecutionStatusChanged` on start. A periodic reconcile stores an `execution_uncertain` sample for live executions that still lack start-boundary evidence; that wall time is the observation, not a reconstructed start.
  - Captures one final sample on orderly shutdown (`SIGTERM`/`SIGINT`, `Shutdown` RPC, or orphan exit). Shutdown drains queued boundary events, then atomically persists the shutdown sample (paired with the last durable sample) and `orderly_shutdown` closure; if the shutdown clock read or persistence fails, closes the session as `uncertain_exit` rather than promoting a stale observation. Server shutdown records host-timing before cancelling the engine task scope so the drain is not aborted.
  - Persist failures log at `warn` and leave diagnostic sampling running.

## Durable ledger

| Table                           | What it stores                                                                                                                                                                                                                                                                                                                                                                                                                           | What it does not store                                        |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------- |
| `engine_host_sessions`          | One engine process lifetime on one host (`live` / `orderly_shutdown` / `uncertain_exit`), monotonic per-host `session_seq`, last-observed clocks (monotonic per boot/clock-pair), optional orderly shutdown clocks. Partial unique index: at most one live session per `host_id`.                                                                                                                                                        | A precise crash timestamp.                                    |
| `host_clock_samples`            | Paired-clock readings with trigger (`startup`, `periodic`, `shutdown`, `execution_start`, `execution_end`, `recovery`, `execution_recovery`, `execution_uncertain`) and optional `execution_id`. `recovery` is the copied previous-session anchor (`execution_id = NULL`); `execution_recovery` is a fresh reading for a live execution; `execution_uncertain` is a late observation that a live execution has no start-boundary sample. | Inferred samples in coverage gaps.                            |
| `host_suspension_brackets`      | Measured suspension _quantity_ inside `[start_wall, end_wall]` (with stored min/max `window_start_wall_unix_ms` / `window_end_wall_unix_ms` so overlap queries match backward-clock windows), or an explicit discontinuity (`BootChanged`, clock reset, host mismatch, …).                                                                                                                                                               | `sleep_start` / `sleep_end` edges.                            |
| `engine_availability_intervals` | Bounds between consecutive sessions (with stored min/max `window_start_wall_unix_ms` / `window_end_wall_unix_ms`). Orderly shutdown → next startup is `orderly_unavailable` with `confirmed=1`. Leftover live or failed-shutdown session is `uncertain_exit` with `confirmed=0`. Unique on `previous_session_id`.                                                                                                                        | Treating the wall-clock gap as engine downtime or host sleep. |
| `metadata.host_timing_since`    | Unix epoch seconds when the tables were created (fresh DB or upgrade).                                                                                                                                                                                                                                                                                                                                                                   | Backfilled historical coverage.                               |

### Restart recovery

- **Previous-session selection:** ordered by monotonic `session_seq DESC, rowid DESC` (not adjustable wall clock), and any leftover `live` rows for the host are closed as `uncertain_exit` inside the startup transaction.
- **Orderly shutdown then start:** previous session stays `orderly_shutdown`; the new session records a confirmed unavailability interval from `shutdown_wall_unix_ms` to the new startup wall. Same-boot recovery may store a measured suspension quantity across that window.
- **Crash / abort / failed-shutdown then start:** a leftover `live` row is closed as `uncertain_exit` (or a failed shutdown already closed it as `uncertain_exit` with `shutdown_* = NULL`). Availability is bounded by last-observed → startup and is unconfirmed. Same-boot recovery may still measure host suspension from the copied `recovery` anchor (`execution_id = NULL`); a reboot stores `BootChanged` rather than sleep. Each live execution on the host then takes a fresh `execution_recovery` sample (`execution_id = Some(id)`).
- **Already-recovered session:** `begin_engine_host_session` checks whether an availability interval already exists for `previous_session_id` before inserting one.

Window queries (`list_host_clock_samples`, `list_host_suspension_brackets`, `list_engine_availability_intervals`) are indexed by host and wall window, ordered oldest-first, and clamp `limit` to `1..=10000`.

## Platform clock semantics

| Platform                      | Continuous clock (advances during sleep)                 | Awake clock (pauses during sleep)                   | Wall anchor                      | Boot identity                          | Optional machine identity                 |
| ----------------------------- | -------------------------------------------------------- | --------------------------------------------------- | -------------------------------- | -------------------------------------- | ----------------------------------------- |
| macOS (`macos_raw_pair`)      | `CLOCK_MONOTONIC_RAW` (`mach_continuous_time`, unslewed) | `CLOCK_UPTIME_RAW` (`mach_absolute_time`, unslewed) | `CLOCK_REALTIME` (Unix epoch ms) | `sysctlbyname("kern.bootsessionuuid")` | `gethostuuid(2)` (zero-wait timeout)      |
| Linux (`linux_boottime_pair`) | `CLOCK_BOOTTIME` (slewed)                                | `CLOCK_MONOTONIC` (slewed)                          | `CLOCK_REALTIME` (Unix epoch ms) | `/proc/sys/kernel/random/boot_id`      | `/etc/machine-id`                         |
| Other OS                      | —                                                        | —                                                   | —                                | —                                      | Returns `ClockError::UnsupportedPlatform` |

### Why macOS pairs `CLOCK_MONOTONIC_RAW` with `CLOCK_UPTIME_RAW`

Both `CLOCK_MONOTONIC_RAW` and `CLOCK_UPTIME_RAW` derive from the same unslewed hardware counter (`mach_continuous_time` and `mach_absolute_time`), matching the pair already used by `tools/boss/engine/spoke/src/main.rs`.

By contrast, `CLOCK_MONOTONIC` on macOS is frequency-slewed by NTP while `CLOCK_UPTIME_RAW` is raw/unslewed. Subtracting `CLOCK_MONOTONIC - CLOCK_UPTIME_RAW` introduces spurious NTP-slew drift while the host is awake: on the test macOS host (booted `2026-11-26 15:48:53`, measured `2026-12-04 11:23`, 7.8 days uptime), `CLOCK_MONOTONIC` trailed `CLOCK_MONOTONIC_RAW` by **5.111 s** (~7.6 ppm slew), whereas `CLOCK_MONOTONIC_RAW - CLOCK_UPTIME_RAW` remained constant at **264,458,093 ms** across awake intervals (varying by `<= 5.8 us` across read brackets).

### Unsupported platforms

Platforms without a verified continuous/awake pair return `ClockError::UnsupportedPlatform`. Downstream consumers must represent unsupported hosts as `OverlapCoverage::Unsupported` / `SleepOverlapTruth::Unknown`, never as an all-awake zero-sleep claim.

## Published uncertainty model

### 1. Per-sample read-bracket uncertainty (`read_uncertainty_ns`)

Each platform sample executes four `clock_gettime` reads in order:

1. `c0 = continuous`
2. `u = awake`
3. `w = realtime`
4. `c1 = continuous`

If `c1 < c0`, the adapter returns `ClockError::NonMonotonicRead`. Otherwise the sample stores `continuous_ns = c0 + (c1 - c0) / 2` and `read_uncertainty_ns = c1 - c0`. Because `c0 <= c(u) <= c1` and `c0 <= c(w) <= c1`, `read_uncertainty_ns` bounds both the skew between the monotonic pair and the anchor skew to `wall_unix_ms`. If preemption or a mid-read suspension stretches `c1 - c0 > 1 ms`, the adapter retries up to 3 times and retains the tightest bracket.

Across two consecutive samples `prev` and `curr`, the bracket bounds are:

- `dc_min = curr.continuous_min_ns().saturating_sub(prev.continuous_max_ns())`
- `dc_max = curr.continuous_max_ns().saturating_sub(prev.continuous_min_ns())`
- `suspended_min_ns = dc_min.saturating_sub(awake_delta_ns)`
- `suspended_max_ns = dc_max.saturating_sub(awake_delta_ns)`
- `read_uncertainty_ns = prev.read_uncertainty_ns + curr.read_uncertainty_ns`

Empirically on Apple Silicon macOS, single-sample `read_uncertainty_ns` is **0.3–30 us** (`<= 0.03 ms`).

### 2. Bracket placement uncertainty and bounded overlap

A `SampleBracket` measures the _total quantity_ of host suspension `S in [S_min, S_max]` inside `[start_wall_unix_ms, end_wall_unix_ms]`. It does **not** locate exact `[sleep_start, sleep_end)` edges inside the bracket.

For any wall-epoch query window `[q_start, q_end]` overlapping a valid same-host bracket with wall-clock in-window length `L_in`, out-of-window length `L_out = (b_end - b_start) - L_in`, and tolerated wall-vs-continuous skew `K = bracket.epoch_skew_abs_ms()`, `bounded_suspension_overlap` computes conservative pigeonhole bounds:

- `max_overlap = min(S_max, L_in + K)`
- `min_overlap = min(max(0, S_min - (L_out + K)), max_overlap)`

Carrying `K` keeps the monotonic suspension quantity distinct from wall-epoch alignment uncertainty: a sub-threshold wall-clock step or long-bracket oscillator/NTP drift cannot silently drop monotonic sleep, fabricate a `Confirmed` overlap, or emit a zero-uncertainty point estimate. When `K = 0`, these reduce to exact pigeonhole bounds.

Across a sequence of non-overlapping brackets covering `[q_start, q_end]`:

- **Full containment (`L_out = 0`)**: every contained bracket contributes its full `[S_min, S_max]`, bounded only by read-bracket uncertainty.
- **Zero-sleep partial overlap (`S_max = 0`)**: yields `[0, 0]` even when the query starts or ends mid-bracket.
- **Non-zero-sleep partial overlap**: yields `[min_overlap, max_overlap]`. A point estimate (`point_suspended_ms`) is emitted **only** when `coverage == OverlapCoverage::Full` (zero uncovered milliseconds and zero discontinuities) **and** `suspended_max_ms - suspended_min_ms <= resolution_ms` (default `1,000 ms`, matching second-granularity execution timestamps). Otherwise `point_suspended_ms` is `None`.
- **Three-valued sleep overlap (`SleepOverlapTruth`)**:
  - `Confirmed` — no discontinuities and `suspended_min_ms > 0` (even on partial brackets when `S_min > L_out`).
  - `None` — `coverage == OverlapCoverage::Full` and `suspended_max_ms == 0`.
  - `Unknown` — any discontinuity, uncovered gap with `suspended_min_ms == 0`, or partial-bracket ambiguity (`suspended_min_ms == 0 < suspended_max_ms`).

### 3. Discontinuities and resets

`evaluate_bracket` never subtracts readings across:

- `HostMismatch` (`identity.host_id` differs — local sleep never applies to remote hosts)
- `MachineMismatch` (both samples carry `machine_id` and they differ)
- `BootChanged` (`identity.boot_id` differs — reboot occurred)
- `ClockPairChanged` (`clock_pair` changed)
- `ContinuousClockReset` (`curr.continuous_ns < prev.continuous_ns`)
- `AwakeClockReset` (`curr.awake_ns < prev.awake_ns`)
- `AwakeExceededContinuous` (`awake_delta_ns > dc_max + awake_skew_tolerance_ns`, default 1 ms)

When wall time steps backwards (`wall_delta_ms < 0`) or diverges from `continuous_delta_ms` by more than `epoch_step_tolerance_ms (2,000 ms) + continuous_delta_ms * epoch_drift_ppm (1,000 ppm) + read_uncertainty_ms`, `evaluate_bracket` still preserves the valid monotonic `suspended_ns` and populates `SampleBracket.epoch_discontinuity`. Any epoch-anchored overlap query touching such a bracket returns `OverlapCoverage::Discontinuity`, `point_suspended_ms = None`, and `SleepOverlapTruth::Unknown`.

## Diagnostic log surface

| Event                                                                   | Level                                | Key fields                                                                                                                                                                                                                           |
| ----------------------------------------------------------------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `host_timing: diagnostic sampler initialized`                           | `INFO`                               | `trigger="startup"`, `host_id`, `boot_id`, `machine_id`, `clock_pair`, `continuous_clock`, `awake_clock`, `units`, `wall_unix_ms`, `continuous_ns`, `awake_ns`, `suspended_since_boot_ms`, `read_uncertainty_ns`, `interval_seconds` |
| `host_timing: awake bracket sampled`                                    | `DEBUG`                              | `trigger`, `host_id`, `boot_id`, `wall_delta_ms`, `continuous_delta_ms`, `awake_delta_ms`, `suspended_ns`, `read_uncertainty_ns`                                                                                                     |
| `host_timing: host suspension measured across bracket`                  | `INFO` (when `suspended_ms >= 1000`) | `start_wall_unix_ms`, `end_wall_unix_ms`, `wall_delta_ms`, `continuous_delta_ms`, `awake_delta_ms`, `suspended_ms`, `suspended_min_ms`, `suspended_max_ms`, `read_uncertainty_ns`, `session_suspended_total_ms`                      |
| `host_timing: wall-clock epoch discontinuity observed across bracket`   | `WARN`                               | `wall_delta_ms`, `continuous_delta_ms`, `epoch_skew_ms`, `suspended_ms`, `read_uncertainty_ns`                                                                                                                                       |
| `host_timing: monotonic clock discontinuity detected; reset anchor`     | `WARN`                               | `discontinuity`, `discontinuities`                                                                                                                                                                                                   |
| `host_timing: diagnostic sampler shutdown`                              | `INFO`                               | `reason`, `availability`, `samples_taken`, `brackets_measured`, `discontinuities`, `epoch_discontinuities`, `session_suspended_total_ms`, `last_*`                                                                                   |
| `host_timing: recovered previous engine session`                        | `INFO`                               | `previous_session_id`, `previous_exit_kind`, `availability_kind`, `confirmed`, `lower_bound_wall_unix_ms`, `upper_bound_wall_unix_ms`                                                                                                |
| `host_timing: failed to persist sample; continuing diagnostic sampling` | `WARN`                               | `trigger`, `execution_id`, `err`                                                                                                                                                                                                     |

## Validation results and isolated sleep acceptance procedure

### Observed results (2026-12-04, macOS Apple Silicon host)

1. **Host clock-pair and `pmset -g log` verification (observed):**
   - Boot time (`kern.boottime`): `2026-11-26 15:48:53` (`kern.bootsessionuuid`: `620BCD1D-079C-4C0C-8AA2-33733AB05B94`, `gethostuuid`: `3CC2B4FD-ABB3-56C8-BD43-F2FE9605E5EA`).
   - `CLOCK_MONOTONIC_RAW = 675,270.625 s`, `CLOCK_MONOTONIC = 675,265.514 s` (5.111 s NTP slew offset), `CLOCK_UPTIME_RAW = 410,812.532 s`.
   - `CLOCK_MONOTONIC_RAW - CLOCK_UPTIME_RAW = 264,458.093 s` (~73.46 h suspended since boot).
   - `pmset -g log` retained only `2026-11-27 11:26:58` onward (~20 h truncated after boot) and summed `200,980 s` across 2,309 `Entering Sleep` records (plus 3 `Idle Sleep` lines with no trailing duration), illustrating why `pmset -g log` cannot replace kernel counters as the primary source.
   - Across 10 consecutive awake `c0 -> u -> w -> c1` reads over 0.5 s: `read_span_ns` was `5.4–29.9 us`, and `suspended_ns` drifted by `5.8 us`.

2. **Isolated real engine startup, periodic sampling, and orderly shutdown (observed):**
   - Ran `env -u BOSS_EVENTS_SOCKET BOSS_HOST_TIMING_INTERVAL_SECONDS=2 RUST_LOG=info,boss_engine_runtime::host_timing=debug bazel run //tools/boss/engine/core:engine -- --socket-path /tmp/boss-test-<uuid>.sock`, observed 3 periodic ticks, then sent `SIGTERM` to the isolated PID (`exit 0`).
   - Startup log: `host_id=local`, `boot_id=620BCD1D-079C-4C0C-8AA2-33733AB05B94`, `machine_id=Some("3CC2B4FD-ABB3-56C8-BD43-F2FE9605E5EA")`, `clock_pair="macos_raw_pair"`, `suspended_since_boot_ms=264458093`, `read_uncertainty_ns=458`.
   - Periodic awake ticks (2 s interval): `wall_delta_ms=1999..2002`, `continuous_delta_ms=1999..2002`, `awake_delta_ms=1999..2002`, `suspended_ns=0` across all 3 ticks, `read_uncertainty_ns=1833..2833`.
   - Orderly shutdown (`signal:SIGTERM`): final 151 ms bracket measured `suspended_ns=42` (`0 ms`), summary reported `samples_taken=5 brackets_measured=4 discontinuities=0 epoch_discontinuities=0 session_suspended_total_ms=0`.

3. **Automated Bazel tests (observed):**
   - `bazel test //tools/boss/engine/host-suspension/...` exercises awake/asleep bracketing, read-bracket bounds, all 7 monotonic discontinuity classes, forward/backward wall-clock steps, 24 h crystal drift, full/partial/pigeonhole/uncovered/discontinuity overlaps, unsupported platforms, sampler error recovery, JSON roundtrips, and live platform clock reads.
   - `bazel test //tools/boss/engine/core:engine_lib_test --test_filter=host_timing` exercises the engine `HostTimingMonitor` startup, periodic ticks, sleep accumulation, reboot/wall-step discontinuities, error recovery, unsupported platform shutdown, live platform monitoring, and durable persist through `WorkDb` (orderly shutdown, crash recovery, execution-boundary samples, bounded window reads).
   - `bazel test //tools/boss/engine/work-db:work_db_test --test_filter=host_timing` pins the additive migration, coverage stamp, crash/orderly/reboot recovery, and the unique live-session constraint.
   - `bazel test //tools/boss/engine/core:host_timing_persist_test` starts an isolated `serve()` engine, asserts the ledger after orderly `Shutdown`, and recovers an unconfirmed availability interval after abort-and-restart.

4. **Owner-controlled live sleep/wake transition (pending owner execution):**
   - Automated runs do not suspend the host machine autonomously. Complete the manual procedure below on a developer Mac to confirm one live sleep/wake cycle end-to-end before claiming live-sleep acceptance.

### Owner-controlled isolated sleep/wake acceptance procedure

1. Pick an isolated socket prefix and start an isolated engine (unset `BOSS_EVENTS_SOCKET` so production is untouched):

   ```sh
   TAG="boss-sleep-$(uuidgen)"
   env -u BOSS_EVENTS_SOCKET \
     BOSS_HOST_TIMING_INTERVAL_SECONDS=5 \
     RUST_LOG=info,boss_engine_runtime::host_timing=debug \
     bazel run //tools/boss/engine/core:engine -- \
     --socket-path "/tmp/${TAG}.sock"
   ```

2. Wait ~12 s for startup plus 2 awake ticks in `/tmp/${TAG}.engine.log`:
   - Confirm one `INFO host_timing: diagnostic sampler initialized` line with `clock_pair="macos_raw_pair"` and non-empty `boot_id`.
   - Confirm 2 `DEBUG host_timing: awake bracket sampled` lines with `suspended_ns` well under 1 ms (`< 1_000_000`).

3. Suspend the machine under owner control for ~2 minutes (either close the lid for 2+ minutes, or schedule a timed wake):

   ```sh
   sudo pmset relative wake 120 && sudo pmset sleepnow
   ```

4. After wake, wait one sampling interval (~6 s) and stop the isolated engine cleanly:

   ```sh
   kill -TERM "$(cat "/tmp/${TAG}.pid")"
   ```

5. Inspect `/tmp/${TAG}.engine.log` and compare with `pmset -g log | grep -E "Entering Sleep|Wake from" | tail -n 10`:
   - Confirm at least one `INFO host_timing: host suspension measured across bracket` line (one per wake/DarkWake slice whose suspended time is `>= 1000 ms`).
   - Confirm `session_suspended_total_ms` in the `INFO host_timing: diagnostic sampler shutdown` summary matches the `pmset` sleep duration within `±(read_uncertainty_ns + 2 s)` (accounting for macOS sleep entry/exit transitions and `pmset` whole-second rounding).
   - Confirm `discontinuities=0` and `epoch_discontinuities=0`.
   - Confirm `awake_delta_ms` across the sleep bracket reflects only awake time (within one sampling interval), not the suspended duration.

6. Clean up `/tmp/${TAG}*` when finished.
