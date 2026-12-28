# Why recompiling `boss_lib` takes a minute

- **Date:** 2026-12-26 (revised 2026-12-28 to recover worker-side metrics from the saved execution logs and add demangled symbol breakdowns).
- **Source snapshot:** `11fe50034329bbf0beecbf3914b909096101a462` (includes [mono#5632](https://github.com/spinyfin/mono/pull/5632)).
- **Config:** ordinary worker Bazel (`--config=agent`: `ci-strip`, pipelined compilation, fastbuild). Remote execution to `grpc://rbe.dubh.org:50051` with zstd cache compression. Caches left on; each run forced a miss with a unique comment in `tools/boss/cli/src/lib.rs`, then reverted.
- **Status:** measurements only. No `boss_lib` code or target flag change. The cause of the 49.8 s output upload in [mono#5632](https://github.com/spinyfin/mono/pull/5632) is **not established** from these runs alone, though worker-side `processOutputsTime` in the four comparable default-flag runs was **0.225–2.205 s** (median **0.296 s**) for the same 54.5 MB (52.0 MiB) rlib class.

## Verdict

**The compiler is not the minute in the measured runs, and artifact size alone does not explain #5632's 49.8 s upload.** Across the **four comparable default-flag runs** (runs 2–5, `--remote_download_outputs=minimal`), the `boss_lib` Rustc action is a median **8.875 s** (range **6.708–11.843 s**): **4.528 s** executing, **0.290 s** worker input setup (`setupTime`), **0.296 s** worker output upload (`processOutputsTime`), **0.386 s** client upload of missing inputs (`uploadTime`), and **0.004 s** queue. Queue time was 2–17 ms on every run, but **worker identity and build-machine load were not recorded**, so this does not prove fleet-wide idleness.

The 54.5 MB (**52.0 MiB**) rlib is large — **54.3%** (29.6 MB / 28.2 MiB) is Mach-O symbol tables, relocations, and `__.SYMDEF` — and `zstd -3` compresses it to **10.0 MB** (**9.53 MiB**, 5.45×). Worker output upload (`processOutputsTime`) on that exact artifact ranged **0.225–2.205 s** across runs 2–5 (nearly 10× variation within one minute of wall time) and **0.385 s** on run 1, versus **49.8 s** in `#5632`'s `--profile` report of the same artifact class.

What made `#5632`'s worker-to-hub output upload take 49.8 s is **not established**. The hub's pinned 65,535-byte HTTP/2 per-stream receive window ([Azure hub connectivity investigation](azure-nativelink-hub-connectivity-readiness-2026-12-22.md)) bounds single-stream uploads by RTT (`~0.63 MiB/s` / `5.24 Mbit/s` at 100 ms RTT), which is a candidate bottleneck at very high RTT, but at `#5632`'s implied compressed wire rate (~0.20 MB/s / ~0.19 MiB/s for 10.0 MB in 49.8 s) that window alone would require **~327 ms RTT** — or another factor (uncompressed transfer, packet loss, staging backpressure, or contention). Worker-to-hub RTT was not measured here.

Do not change `boss_lib`, host Bazel flags, or remote-execution config in this change.

## Method

Five sequential `bazel build //tools/boss/cli:boss_lib` runs on `brians-laptop`, 2026-12-26 19:35–19:37 UTC. Local load averages were 4.50–9.20 (laptop load only, not build-machine load). `--execution_log_json_file` recorded `SpawnMetrics` (saved in `/tmp/boss-lib-measure/ordinary-r{1..5}.json`).

- **Run 1** passed `--remote_download_outputs=toplevel` so the rlib could be unpacked for inspection; it is **excluded from the comparable timing statistics** because downloading the rlib drove `networkTime` to `11.216 s`.
- **Runs 2–5** used the repository default (`--remote_download_outputs=minimal`). Only **four** comparable default-flag runs exist from that session.

Each run produced one remote `Rustc` spawn (`cacheHit=false`, `runner=remote`).

**Worker identity and build-machine load (not recorded):** `SpawnExec` emitted by Bazel's `--execution_log_json_file` has **no `worker` field at all** (confirmed by inspecting all keys in the saved JSON logs). The remote worker name is carried in `ExecutedActionMetadata.worker`, which was not captured here. Neither worker identity nor build-machine CPU/I/O/network load is available in these logs. Queue time (`2–17 ms`) is reported as a dispatch-wait observation only, not as proof of a quiet fleet.

A sixth forced rebuild was not possible during the 2026-12-26 session: after these five, `rbe.dubh.org:50051` stopped answering (`ConnectTimeoutException` / `UNAVAILABLE: io exception`). At that time, Tailscale still reached `headcrash` from the laptop via `DERP(dfw)` (~122 ms); note that this is the **client-to-hub** path, not the **worker-to-hub** path that bounds output upload. Release-configuration timings, `bazel build //tools/boss/cli:boss` wall times, and a second crate's action breakdown were therefore not collected.

## Ordinary configuration (runs 2–5 comparable; run 1 separate)

Times are seconds from `metrics.*` in Bazel 9.3.3 `SpawnMetrics`. Column semantics matter:

- **`setupTime` (worker input fetch + setup):** worker start to execution start (includes fetching missing inputs on the worker).
- **`executionWallTime` (execute):** remote `rustc` wall time.
- **`processOutputsTime` (worker output upload):** execution end to worker output upload completion — the phase comparable to `#5632`'s `--profile` "uploading the output".
- **`uploadTime` (client missing-input upload):** client stopwatch around `uploadInputsIfNotPresent` before execution.
- **`fetchTime` (client output download):** client stopwatch around `downloadOutputs` after execution. It does **not** measure whether the worker already had toolchain inputs.
- **`networkTime` / `parseTime`:** client-side remote transport and action parsing overhead.

Output size was **54,511,664 bytes** (**54.5 MB** / **52.0 MiB**) on every run. Inputs were 564 files / `1,206,735,620` bytes (**1.21 GB** / **1.12 GiB**).

### Comparable default-flag runs (runs 2–5, `minimal` download)

| Run        | Wall (`bazel`) | Action total |       Queue | Worker setup (`setupTime`) | Execute (`executionWallTime`) | Worker upload (`processOutputsTime`) | Client in-upload (`uploadTime`) | Client out-fetch (`fetchTime`) |     Network |       Parse | Laptop load (1 m) |
| ---------- | -------------: | -----------: | ----------: | -------------------------: | ----------------------------: | -----------------------------------: | ------------------------------: | -----------------------------: | ----------: | ----------: | ----------------: |
| 2          |           8.24 |        7.859 |       0.002 |                      0.186 |                         4.624 |                                0.225 |                           0.379 |                          0.002 |       1.338 |       0.561 |              4.50 |
| 3          |          12.20 |       11.843 |       0.004 |                      0.392 |                         4.429 |                                2.205 |                           0.408 |                          0.001 |       3.665 |       0.411 |              5.40 |
| 4          |          10.22 |        9.892 |       0.017 |                      0.443 |                         6.707 |                                0.247 |                           0.393 |                              — |       1.190 |       0.557 |              6.55 |
| 5          |           7.11 |        6.708 |       0.004 |                      0.121 |                         4.433 |                                0.344 |                           0.304 |                              — |       0.892 |       0.283 |              9.20 |
| **median** |       **9.23** |    **8.875** |   **0.004** |                  **0.289** |                     **4.528** |                            **0.295** |                       **0.386** |                **0.002** (n=2) |   **1.264** |   **0.484** |                   |
| **range**  |     7.11–12.20 | 6.708–11.843 | 0.002–0.017 |                0.121–0.443 |                   4.429–6.707 |                          0.225–2.205 |                     0.304–0.408 |                    0.001–0.002 | 0.892–3.665 | 0.283–0.561 |                   |

### Excluded non-comparable run (run 1, `--remote_download_outputs=toplevel`)

| Run                     | Wall (`bazel`) | Action total | Queue | Worker setup (`setupTime`) | Execute (`executionWallTime`) | Worker upload (`processOutputsTime`) | Client in-upload (`uploadTime`) | Client out-fetch (`fetchTime`) | Network | Parse | Laptop load (1 m) |
| ----------------------- | -------------: | -----------: | ----: | -------------------------: | ----------------------------: | -----------------------------------: | ------------------------------: | -----------------------------: | ------: | ----: | ----------------: |
| 1 (`toplevel` download) |          20.76 |       19.019 | 0.004 |                      0.210 |                         6.329 |                                0.385 |                           0.530 |                          0.004 |  11.216 | 0.006 |              6.47 |

The listed phases account for all but ~0.33–0.54 s of `totalTime` on every run (e.g. run 2: sum `7.317 s` vs `7.859 s`; run 3: `11.515 s` vs `11.843 s`).

`#5632`'s one ordinary run of the same target (from `--profile` JSON action times): 82 s action, 7.4 s queued, 4.2 s fetching, 19.9 s executing, **49.8 s uploading the output**. Release in that PR was a single sample (228 s before / 153 s after) and is not re-measured here.

Execute time (4.4–6.7 s) is in the same band as `#5632`'s local `-Ztime-passes` total of 10.5 s. The extra minute in `#5632` is not LLVM.

## Worker output upload time versus size

The rlib is **54.5 MB** (**52.0 MiB**) uncompressed. `zstd -3` (the hub's configured level) compresses it to **9,995,156 bytes** (**10.0 MB** / **9.53 MiB**, 5.45×). `--remote_cache_compression` is on, so the wire blob is about 10.0 MB (9.53 MiB).

Comparing **worker output upload** (`processOutputsTime` in this session vs `#5632`'s `--profile` "uploading the output"):

| Observation                  |       Uncompressed | Compressed (`zstd -3`) | Worker upload | Implied uncompressed rate | Implied compressed wire rate |
| ---------------------------- | -----------------: | ---------------------: | ------------: | ------------------------: | ---------------------------: |
| Runs 2–5 fastest (run 2)     | 54.5 MB (52.0 MiB) |     10.0 MB (9.53 MiB) |       0.225 s |    ~242 MB/s (~231 MiB/s) |     ~44.4 MB/s (~42.4 MiB/s) |
| Runs 2–5 median              | 54.5 MB (52.0 MiB) |     10.0 MB (9.53 MiB) |       0.295 s |    ~185 MB/s (~176 MiB/s) |     ~33.8 MB/s (~32.3 MiB/s) |
| Runs 2–5 slowest (run 3)     | 54.5 MB (52.0 MiB) |     10.0 MB (9.53 MiB) |       2.205 s |  ~24.7 MB/s (~23.6 MiB/s) |     ~4.53 MB/s (~4.32 MiB/s) |
| Run 1 (`toplevel`, excluded) | 54.5 MB (52.0 MiB) |     10.0 MB (9.53 MiB) |       0.385 s |    ~142 MB/s (~135 MiB/s) |     ~26.0 MB/s (~24.8 MiB/s) |
| `#5632` ordinary run         |           ~52 MB\* |             ~9.5–10 MB |        49.8 s |    ~1.1 MB/s (~1.0 MiB/s) |     ~0.20 MB/s (~0.19 MiB/s) |

_\*`#5632` reported "52 MB", matching 52.0 MiB (54.5 MB) for the same rlib class._

Two observations follow:

1. Even within our four comparable runs, `processOutputsTime` jumped nearly 10× on run 3 (`0.225 s` → `2.205 s`) for the exact same blob.
2. `#5632`'s **49.8 s** is **22×–221×** slower than runs 2–5 here. Size alone does not explain it.

**HTTP/2 flow-control ceiling arithmetic:** With a static **65,535-byte** per-stream HTTP/2 receive window (`window / RTT`), the single-stream wire ceiling is:

| RTT (worker → hub) | Single-stream ceiling (MB/s) | Single-stream ceiling (MiB/s) | Single-stream ceiling (Mbit/s) |
| -----------------: | ---------------------------: | ----------------------------: | -----------------------------: |
|              10 ms |                    6.55 MB/s |                    6.25 MiB/s |                    52.4 Mbit/s |
|              49 ms |                    1.34 MB/s |                    1.28 MiB/s |                    10.7 Mbit/s |
|              65 ms |                    1.01 MB/s |                    0.96 MiB/s |                     8.1 Mbit/s |
|             100 ms |                    0.66 MB/s |                    0.62 MiB/s |                     5.2 Mbit/s |
|             327 ms |                    0.20 MB/s |                    0.19 MiB/s |                     1.6 Mbit/s |

Thus, a 100 ms relayed path caps a single stream at **~0.63 MiB/s** (**5.24 Mbit/s**, matching the Azure doc), not 5 MiB/s. At `#5632`'s compressed wire rate (~0.20 MB/s / ~0.19 MiB/s for ~10 MB in 49.8 s), a 65,535-byte window alone would require **~327 ms RTT** — or another cause (uncompressed transfer, packet loss, zstd staging backpressure, or contention). Because worker-to-hub RTT was not recorded for `#5632` or for these runs, the window arithmetic alone does **not** prove the cause of `#5632`'s 49.8 s upload.

## What fills the rlib

`libboss-22459930.rlib` is an `ar` archive of `__.SYMDEF`, `lib.rmeta`, and 16 codegen-unit Mach-O objects (`debuginfo=0`, `-Cembed-bitcode=no`, `-Cstrip=symbols`). rustc flags from `bazel aquery`.

| Member                                                 |          Bytes |        Size (MB / MiB) |    Share |
| ------------------------------------------------------ | -------------: | ---------------------: | -------: |
| 16 object files on disk                                |     34,789,280 |     34.8 MB / 33.2 MiB |    63.8% |
| of which Mach-O payload (`__text` + unwind + data)     |     13,603,664 |     13.6 MB / 13.0 MiB |    25.0% |
| of which `__text`                                      |      9,847,240 |       9.8 MB / 9.4 MiB |    18.1% |
| of which `eh_frame` + `compact_unwind` + except tables |      3,255,592 |       3.3 MB / 3.1 MiB |     6.0% |
| of which symbol/reloc/string-table overhead            |     21,185,616 |     21.2 MB / 20.2 MiB |    38.9% |
| `lib.rmeta` (one `__DWARF,.rmeta` section)             |     11,314,032 |     11.3 MB / 10.8 MiB |    20.8% |
| `__.SYMDEF` (archive symbol index)                     |      8,405,176 |       8.4 MB / 8.0 MiB |    15.4% |
| **rlib total**                                         | **54,511,664** | **54.5 MB / 52.0 MiB** | **100%** |

`otool -l` on the objects: **86,717** `nsyms`, **15,757,200 B** (**15.8 MB** / **15.0 MiB**) `strsize`, **503,024** relocations. `__.SYMDEF` plus object-file overhead is **29,590,792 B** (**29.6 MB** / **28.2 MiB**, 54.3% of the rlib): mangled names, not DWARF and not LLVM bitcode.

`nm -n -U` on `__text` across all 16 `.rcgu.o` files finds 33,991 entries (16 are linker-local `ltmp0` markers, one per CGU) = **33,975** unique real functions, with **zero** real functions appearing in more than one codegen unit. That rules out cross-CGU duplicate-function removal under `-C codegen-units=1`, but **does not measure** whether `-C codegen-units=1` would shrink symbol tables, relocations, or `__.SYMDEF`; its total rlib-size effect is **untested**.

### Top generic functions and types (demangled from `__text`)

All 33,991 `__text` symbols were demangled with `/usr/bin/c++filt` (stripping Mach-O's extra leading underscore). Symbol `__text` byte sizes are estimated from consecutive symbol addresses inside each `.rcgu.o` (section end for the final symbol), summing to the exact **9,847,240 B** `__text` total. Mangled-name bytes are summed over the symbol strings.

#### Top 12 generic functions (grouped by demangled path without type args)

| `__text` bytes | Mangled name bytes | Instantiations | Generic function                                                           |
| -------------: | -----------------: | -------------: | -------------------------------------------------------------------------- |
|      2,304,872 |          1,009,244 |          3,830 | `<_ as serde_core::ser::Serialize>::serialize::<_>`                        |
|        684,168 |             24,186 |            178 | `<_ as clap_builder::derive::Args>::augment_args_for_update`               |
|        635,100 |             22,228 |            178 | `<_ as clap_builder::derive::Args>::augment_args`                          |
|        283,128 |            315,198 |          1,134 | `<_ as serde_core::ser::SerializeMap>::serialize_value::<_>`               |
|        274,096 |            366,741 |          1,764 | `core::ptr::drop_glue::<_>`                                                |
|        246,660 |             32,453 |            216 | `<_ as clap_builder::derive::FromArgMatches>::update_from_arg_matches_mut` |
|        219,168 |             30,941 |            216 | `<_ as clap_builder::derive::FromArgMatches>::from_arg_matches_mut`        |
|        201,840 |            474,181 |          1,032 | `<_ as core::iter::traits::iterator::Iterator>::try_fold::<_>`             |
|        199,440 |            426,791 |          1,493 | `<_ as serde_core::ser::SerializeStruct>::serialize_field::<_>`            |
|        189,344 |            198,849 |            750 | `<_ as serde_core::ser::Serializer>::collect_seq::<_>`                     |
|        134,268 |              5,379 |             37 | `<_ as clap_builder::derive::Subcommand>::augment_subcommands_for_update`  |
|        129,672 |              5,148 |             38 | `<_ as clap_builder::derive::Subcommand>::augment_subcommands`             |

_(For reference, `boss::output::print_entity::<_>`is the largest first-party generic function at 92,088 B`\__text`, 24,401 B mangled names, 171 instantiations.)_

#### Top 12 types overall in generic arguments (by `__text` bytes)

_(A symbol is counted once per distinct type appearing inside its `<...>` generic arguments; container and serializer types co-occur across the same instantiations.)_

| `__text` bytes | Mangled name bytes | Instantiations | Type / trait in generic arguments      |
| -------------: | -----------------: | -------------: | -------------------------------------- |
|      2,569,956 |          3,975,358 |         12,836 | `alloc::vec::Vec`                      |
|      2,306,172 |          1,011,676 |          3,838 | `serde_core::ser::Serialize`           |
|      1,616,692 |            980,317 |          3,204 | `serde_json::ser::Serializer`          |
|      1,357,404 |            182,586 |            928 | `clap_builder::derive::Args`           |
|        655,776 |          1,294,131 |          4,129 | `serde_json::ser::CompactFormatter`    |
|        638,104 |            447,027 |          2,394 | `clap_builder::derive::FromArgMatches` |
|        615,664 |            522,696 |          1,909 | `serde_json::value::ser::Serializer`   |
|        585,112 |          1,280,090 |          4,481 | `alloc::string::String`                |
|        572,772 |            589,603 |          1,856 | `serde_json::ser::PrettyFormatter`     |
|        562,584 |            576,596 |          1,810 | `std::io::stdio::StdoutLock`           |
|        498,512 |            809,645 |          2,812 | `serde_json::ser::Compound`            |
|        468,480 |          1,637,943 |          4,609 | `core::slice::iter::Iter`              |

#### Top 10 domain types (`boss_protocol` / `boss`, by `__text` bytes)

| `__text` bytes | Mangled name bytes | Instantiations | Type                                             |
| -------------: | -----------------: | -------------: | ------------------------------------------------ |
|        305,140 |            155,173 |            545 | `boss_protocol::types::task::Task`               |
|        216,960 |             19,315 |             79 | `boss_protocol::wire::events::FrontendEvent`     |
|        101,528 |             13,788 |             82 | `boss::gatekeeper::ResolveArgs`                  |
|         87,112 |            143,851 |            605 | `boss::CliError`                                 |
|         70,824 |             11,305 |             58 | `boss::work_update_args::TaskUpdateArgs`         |
|         58,564 |             68,005 |            264 | `boss_protocol::types::attention::Attention`     |
|         55,452 |              1,395 |             10 | `boss::commands::Commands`                       |
|         53,192 |             69,753 |            256 | `boss_protocol::types::project::Project`         |
|         51,516 |             53,660 |            206 | `boss_protocol::types::product::Product`         |
|         47,976 |             29,009 |            118 | `boss_protocol::types::execution::WorkExecution` |

Notice that `serde_json` instantiates `Serialize::serialize` across **three** serializer/formatter combinations (`CompactFormatter`, `PrettyFormatter`, and `serde_json::value::ser::Serializer`), which multiplies both `__text` and mangled-name overhead for every `boss_protocol` type serialized in the CLI.

## Why no `boss_lib` change

- Across the four comparable default-flag runs (2–5), action total varies by **5.1 s** (**6.708–11.843 s**). Worker output upload (`processOutputsTime`) varies by **2.0 s** (**0.225–2.205 s**).
- `-C codegen-units=1` would not remove cross-CGU duplicate functions (there are none), but its effect on symbol tables, relocations, and `__.SYMDEF` is **untested**.
- `-Cstrip=symbols` is already on via `ci-strip` and, as that config documents, does not change rlib output.
- Splitting `boss_lib` or collapsing `serde_json` formatter instantiations is a plausible **size** optimization (54.5 MB / 52.0 MiB rlib), but the root cause of `#5632`'s 49.8 s upload is not yet established.

## Recommended next step

1. **Measure the real worker-to-hub output upload path** on the next run that hits a slow upload (capturing `ExecutedActionMetadata.worker`, build-machine load, `processOutputsTime` / profile `upload` span, and worker-to-hub RTT).
2. **Do not raise the hub's HTTP/2 per-stream receive window blindly.** The **65,535-byte** per-stream receive window (paired with a **32 MiB** connection receive window and **200** max concurrent streams) is the fork's built-in default from the compressed-upload flow-control change, so that 4-slot per-partition zstd staging backpressure cannot deadlock connection-window credit, and adaptive windowing was rejected ([Azure hub connectivity investigation](azure-nativelink-hub-connectivity-readiness-2026-12-22.md)). `hub.json5` does not set these values today, but the fork reads them from the listener (see [HTTP/2 window assessment](#http2-window-assessment-2026-12-28)), so a change belongs in `hub.json5`. Changing it risks reintroducing the upload deadlock seen in the 2026-12-11 rollout; any proposed change must pass the compressed-upload round-trip regression.
3. **Keep worker-to-hub links direct** (avoiding DERP relays) and re-measure `boss_lib` (ordinary and `--config=release`), a comparison crate of similar size, and optionally `-C codegen-units=1` rlib size once hub telemetry is available.
4. Separately, if shrinking `boss_lib` itself is desired for artifact size or linker memory, the concrete lever shown by the symbol breakdown is reducing redundant `serde_json` formatter instantiations (`CompactFormatter` / `PrettyFormatter` / `value::ser::Serializer`) over `boss_protocol` types rather than splitting crates blindly.

## HTTP/2 window assessment (2026-12-28)

**Verdict: unproven, and no settings change is made.** The 65,535-byte stream window is a real per-stream ceiling, but nothing measured so far shows it caused the 49.8 s upload in `#5632`. The measurements that would show it (worker identity, worker-to-hub round trip and path, load, per upload) were not recorded for that run, and could not be collected for this assessment. This section records what is known, the values to test if the window is later shown to matter, and what is needed to test them.

### What the window can and cannot explain

A single upload stream moves at most `window / RTT`. For the 10.0 MB (9,995,156 B) compressed blob, the ceiling of the current 65,535-byte window is:

| RTT to hub | Ceiling at 64 KiB | Best-case time for the 10.0 MB blob | Ceiling at 256 KiB | Best-case time at 256 KiB |
| ---------: | ----------------: | ----------------------------------: | -----------------: | ------------------------: |
|       1 ms |         65.5 MB/s |                              0.15 s |           262 MB/s |                    0.04 s |
|    10.5 ms |         6.24 MB/s |                               1.6 s |          25.0 MB/s |                    0.40 s |
|      16 ms |         4.10 MB/s |                               2.4 s |          16.4 MB/s |                    0.61 s |
|      49 ms |         1.34 MB/s |                               7.5 s |          5.35 MB/s |                     1.9 s |

- **`#5632`'s 49.8 s is not explained by the window on a near path.** If the 10.0 MB compressed blob was sent, the window alone needs a ~327 ms round trip. If the full 52 MB went uncompressed, it needs ~60 ms (`65,535 B / (54,511,664 B / 49.8 s)`). Neither is normal between machines on one network. Load on the hub or worker, a relayed Tailscale path, or slow storage remain open.
- **The quiet runs are consistent with a LAN path.** Runs 2–5 moved the compressed blob in 0.225–2.205 s (0.225, 2.205, 0.247 and 0.344 s; median ~0.296 s, ~34 MB/s). At the median and for the fastest runs, a 64 KiB window allows that only at about 2 ms or less (run 5, 0.344 s, implies about 2.3 ms), so those uploads were close to the hub. Run 3 (2.205 s, ~4.5 MB/s) fits a 64 KiB window at about 14.5 ms, above the 10.5 ms laptop median measured below (a different path); its worker and round trip were not recorded, so it may be a more distant worker or be slowed by something else. `processOutputsTime` also includes work other than the transfer, so these figures bound the round trip from above rather than measuring it. They bound the paths those runs used, not the one `#5632` used.
- **A distant worker is a clear case.** Azure round trips of 34–48 ms (reported from the hub to an Azure VM; the repo does not otherwise record this, and the [Azure hub connectivity investigation](azure-nativelink-hub-connectivity-readiness-2026-12-22.md) has only about 49 ms to Ashburn from the hub site against a public endpoint, with the real Azure VM path unmeasured) cap each upload at about 11–15 Mbps (1.3–1.9 MB/s). Azure workers currently run only tests with small outputs, so this does not slow any build today.

### What was measured in this assessment

Read-only `tailscale ping --until-direct=false -c 20` from the developer laptop to `headcrash` (the hub) on 2026-12-28 (about 11:45 CST), path **direct** (`45.31.76.41:1028`, no DERP relay): min 7 ms, median 10.5 ms, max 53 ms; samples 13, 8, 53, 10, 8, 9, 18, 11, 8, 7, 17, 11, 18, 13, 17, 15, 8, 9, 10, 7 ms. One sample (53 ms) is five times the median, so the round trip on a direct path still varies more than 7× within 20 s. This is the laptop-to-hub client path, not a worker-to-hub path, and a Tailscale disco ping is not a TCP round trip. At the median it caps one stream at about 6.2 MB/s. No upload was timed, and no worker or hub host was read.

### Not collected, and why

- **Per-upload worker, RTT, path, load and upload time on busy and quiet periods.** These need either read access to the worker and hub hosts or a build that hits a slow upload while instrumented. This run made no change to, and ran nothing on, the live hub or any worker.
- **The measured peak number of concurrent streams.** The repo has no record of it, and the hub's own counters were not read. Without it the stream count cannot be lowered safely, and the memory bound below is a ceiling, not an observation.
- **Before and after upload times, the regression test with new values, and the cross-host canary.** The canary runs on the live hub's machine. The repo owner has since approved running the canary, the regression run and the timings; the measurements above are still missing, and that approval does not cover a live hub rollout.

### Candidate values, if the window is later shown to matter

The fork reads the three settings from `HttpServerConfig`, so they go in `hub.json5` at `servers[name="public"].listener.http.advanced_http` (the server that client and worker uploads use; `listener.http` itself rejects unknown keys, so they must not sit directly under it), e.g. `listener: { http: { advanced_http: { experimental_http2_initial_stream_window_size: 262144, ... } } }`, and the fork's defaults stay as they are: `experimental_http2_initial_stream_window_size`, `experimental_http2_initial_connection_window_size`, and `experimental_http2_max_concurrent_streams`. The startup check requires `connection window > 2 × streams × stream window`, and it rejects `experimental_http2_adaptive_window: true`. That check, compression and the timeouts stay as they are. The three values must change together:

| Stream window | Streams | Connection window must exceed | Connection window with the current 1.28× margin | Worst-case buffered data per connection (`streams × stream window`) |
| ------------: | ------: | ----------------------------: | ----------------------------------------------: | ------------------------------------------------------------------: |
|  65,535 (now) |     200 |                      25.0 MiB |                                    32 MiB (now) |                                                            12.5 MiB |
|       131,072 |     200 |                      50.0 MiB |                                          64 MiB |                                                            25.0 MiB |
|   **262,144** |     200 |                     100.0 MiB |                                     **128 MiB** |                                                            50.0 MiB |
|       524,288 |     200 |                     200.0 MiB |                                         256 MiB |                                                           100.0 MiB |
|     1,048,576 |     200 |                     400.0 MiB |                                         512 MiB |                                                           200.0 MiB |

The suggested first candidate is a **262,144-byte stream window, 200 streams and a 134,217,728-byte connection window**. It raises every ceiling 4×, keeps the same 1.28× margin over the check as the current values (134,217,728 against 104,857,600 required), and stays far below the `u32` limit. Each client connection has its own connection window, so the hub's worst case is that per-connection figure (50 MiB, up from 12.5 MiB) times the number of simultaneous connections. That connection count was not measured, and neither was the hub's free memory. Both are needed before this can be called safe. If the measured peak is well below 200 streams, lowering the stream count lets the stream window rise without raising the memory ceiling in proportion.

To restore the current behaviour, remove the three settings from `servers[name="public"].listener.http.advanced_http` in `hub.json5` (the fork's defaults are 65,535 / 32 MiB / 200) and redeploy the hub through the normal gated rollout.

### Recommended next step

1. Record worker, round trip, path (direct or relayed) and load with the next upload that takes more than a few seconds, and compare it against `64 KiB / RTT`. If it runs near that limit, test the candidate values above. If it does not, the cause is elsewhere and the settings stay.
2. Read the hub's peak concurrent streams and connection count from its own counters, and its free memory, so the stream count and memory bound can be chosen rather than assumed.
3. If a change is pursued, the canary, regression run and timings are approved by the repo owner but not yet done; the hub rollout needs separate approval. The canary needs a client and worker on another host, `hub_compressed_bytestream_round_trip` passing with the new values, and at least five timed uploads of the same large output before and after, on the local network and on a path with a longer round trip.
