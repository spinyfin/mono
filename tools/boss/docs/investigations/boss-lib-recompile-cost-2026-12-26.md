# Why recompiling `boss_lib` takes a minute

- **Date:** 2026-12-26.
- **Source snapshot:** `11fe50034329bbf0beecbf3914b909096101a462` (includes [mono#5632](https://github.com/spinyfin/mono/pull/5632)).
- **Config:** ordinary worker Bazel (`--config=agent`: `ci-strip`, pipelined compilation, fastbuild). Remote execution to `grpc://rbe.dubh.org:50051` with zstd cache compression. Caches left on; each run forced a miss with a unique comment in `tools/boss/cli/src/lib.rs`, then reverted.
- **Status:** measurements only. No `boss_lib` code or target flag change: quiet-period action time is already compiler-bound, and the minute-plus times follow the remote upload path, not rustc.

## Verdict

**The compiler is not the minute.** On a quiet fleet, the `boss_lib` Rustc action is a median **9.9 s** (range 6.7–19.0 s over five runs): **4.6 s** executing, **0.4 s** uploading, queue and input-fetch near zero. rustc's own work matches that execute time. The 54.5 MiB rlib is large — more than half of it is Mach-O symbol tables — but **upload time does not follow artifact size**. The same 54.5 MiB blob uploaded in 0.30–0.53 s here and in 49.8 s in #5632.

The minute-plus figure is worker-to-hub output upload (and queue) when the NativeLink path is busy or high-RTT. The hub's 65,535-byte HTTP/2 per-stream window already bounds that upload by RTT ([Azure hub connectivity investigation](azure-nativelink-hub-connectivity-readiness-2026-12-22.md)). Do not change `boss_lib`, host Bazel flags, or remote-execution config in this change. The next step is the hub window / Tailscale direct path, not a crate split or fewer derives.

## Method

Five sequential `bazel build //tools/boss/cli:boss_lib` runs on `brians-laptop`, 2026-12-26 19:35–19:37 UTC. Local load averages 4.5–9.4. `--execution_log_json_file` for SpawnMetrics. Run 1 also passed `--remote_download_outputs=toplevel` so the rlib could be unpacked; runs 2–5 used the repository default `minimal`. One remote Rustc spawn per run, `cacheHit=false`, `runner=remote`. The execution log's `worker` field was empty on every spawn; queue time of 2–17 ms is the occupancy signal (idle).

A sixth forced rebuild was not possible: after these five, `rbe.dubh.org:50051` stopped answering (`ConnectTimeoutException` / `UNAVAILABLE: io exception`). Tailscale still reached `headcrash` only via `DERP(dfw)` (~122 ms). Release-configuration timings, `bazel build //tools/boss/cli:boss` wall times, and a second crate's action breakdown were therefore not collected. The size-held-constant comparison is this session versus #5632's single ordinary run of the same rlib.

## Ordinary configuration (five runs)

Times are seconds from `metrics.{totalTime,queueTime,fetchTime,executionWallTime,uploadTime,networkTime}`. Output size was **54,511,664** bytes on every run. Inputs were 564 files / 1.21 GiB; fetch stayed at a few milliseconds, so the worker already had the toolchain and dependency metadata.

| Run                   | Wall (`bazel`) | Action total |       Queue |       Fetch |     Execute |      Upload |      Network | Local load (1 m) |
| --------------------- | -------------: | -----------: | ----------: | ----------: | ----------: | ----------: | -----------: | ---------------: |
| 1 (toplevel download) |          20.76 |       19.019 |       0.004 |       0.004 |       6.329 |       0.530 |       11.216 |             6.47 |
| 2                     |           8.24 |        7.859 |       0.002 |       0.002 |       4.624 |       0.379 |        1.338 |             4.50 |
| 3                     |          12.20 |       11.843 |       0.004 |       0.001 |       4.429 |       0.408 |        3.665 |             5.40 |
| 4                     |          10.22 |        9.892 |       0.017 |           — |       6.707 |       0.393 |        1.190 |             6.55 |
| 5                     |           7.11 |        6.708 |       0.004 |           — |       4.433 |       0.304 |        0.892 |             9.20 |
| **median**            |      **10.22** |    **9.892** |   **0.004** |   **0.002** |   **4.624** |   **0.393** |    **1.338** |                  |
| **range**             |     7.11–20.76 | 6.708–19.019 | 0.002–0.017 | 0.001–0.004 | 4.429–6.707 | 0.304–0.530 | 0.892–11.216 |                  |

Run 1's 11 s `networkTime` is the client download of the rlib, not worker upload. Runs 2–5 (minimal download) put network at 0.9–3.7 s. Upload is a tight 0.30–0.53 s band.

#5632's one ordinary run of the same target: 82 s action, 7.4 s queued, 4.2 s fetching, 19.9 s executing, **49.8 s uploading**. Release in that PR was a single sample (228 s before / 153 s after) and is not re-measured here.

Quiet-period execute (4.4–6.7 s) is in the same band as #5632's local `-Ztime-passes` total of 10.5 s. The extra minute is not LLVM.

## Upload time versus size

The rlib is 54.5 MiB uncompressed. `zstd -3` (the hub's configured level) compresses it to **9.99 MiB** (5.45×). `--remote_cache_compression` is on, so the wire blob is about 10 MiB.

| Observation                   | Uncompressed |  Upload | Implied uncompressed rate |
| ----------------------------- | -----------: | ------: | ------------------------: |
| This session, five-run median |     54.5 MiB | 0.393 s |                ~139 MiB/s |
| This session, slowest upload  |     54.5 MiB | 0.530 s |                ~103 MiB/s |
| #5632 ordinary run            |       52 MiB |  49.8 s |                ~1.0 MiB/s |

Same artifact class, two orders of magnitude in upload time. Size does not explain the minute. A 64 KiB HTTP/2 window at ~65 ms RTT is ~1 MiB/s, which matches #5632; LAN RTT matches the 0.4 s band. Raising that window is the change that would cut congested uploads; shrinking the rlib would only scale a BDP-limited transfer linearly.

## What fills the rlib

`libboss-22459930.rlib` is an `ar` archive of `__.SYMDEF`, `lib.rmeta`, and 16 codegen-unit Mach-O objects (`debuginfo=0`, `-Cembed-bitcode=no`, `-Cstrip=symbols`). rustc flags from `bazel aquery`.

| Member                                                 |          Bytes |    Share |
| ------------------------------------------------------ | -------------: | -------: |
| 16 object files on disk                                |     34,789,280 |    63.8% |
| of which Mach-O payload (`__text` + unwind + data)     |     13,603,664 |    25.0% |
| of which `__text`                                      |      9,847,240 |    18.1% |
| of which `eh_frame` + `compact_unwind` + except tables |      3,255,592 |     6.0% |
| of which symbol/reloc/string-table overhead            |     21,185,616 |    38.9% |
| `lib.rmeta` (one `__DWARF,.rmeta` section)             |     11,314,032 |    20.8% |
| `__.SYMDEF` (archive symbol index)                     |      8,405,176 |    15.4% |
| **rlib total**                                         | **54,511,664** | **100%** |

`otool -l` on the objects: **86,717** `nsyms`, **15.8 MiB** `strsize`, **503,024** relocations. SYMDEF plus object-file overhead is **29.6 MiB** (54% of the rlib): mangled names, not DWARF and not LLVM bitcode.

`nm` on `__text`: 33,975 unique functions, **zero** appearing in more than one codegen unit. `-C codegen-units=1` would not remove duplicated generics. Name-table bytes are dominated by instantiations whose first v0 crate id is `core` (3.2 MiB of names), `serde_json` (1.8 MiB), `serde_core` (0.9 MiB), `alloc` (0.7 MiB), `boss_protocol` (0.4 MiB), `clap_builder` (0.3 MiB). 15,193 text symbols mention `serde`, 18,033 mention `boss_protocol`, 7,270 mention `clap`. That matches #5632's derive-expansion suspicion for _why the rlib is large_; it does not match _why the action takes a minute_.

## Why no `boss_lib` change

A `boss_lib` source or rustc-flag change is only worth shipping when the measured gain is larger than run-to-run variation.

- Quiet-period action total varies by **12 s** (6.7–19.0). Upload varies by **0.2 s**. No rlib-size tweak can show up above that noise while the path is healthy.
- `codegen-units=1` is the obvious size lever; there are no cross-CGU duplicate functions to drop.
- `-Cstrip=symbols` is already on via `ci-strip` and, as that config documents, does not change rlib output.
- Splitting `boss_lib` is out of scope here and would not fix a BDP-limited upload of whatever rlib remains.

## Recommended next step

1. **Raise the NativeLink hub's HTTP/2 per-stream receive window** so a single worker output upload can use the LAN/WAN bandwidth already measured at the hub site. The bound and the 65,535-byte setting are recorded in the Azure connectivity investigation; this is a hub config change, not a `boss_lib` change.
2. **Keep Tailscale on a direct path to `headcrash`.** After the five runs, this laptop only reached the hub via `DERP(dfw)` and port 50051 timed out. A relayed 100 ms+ RTT with a 64 KiB window is a ~5 MiB/s ceiling before load.
3. Re-measure `boss_lib` (ordinary and `--config=release`) and one similar-sized first-party rlib once the hub answers again, with the worker id populated if NativeLink can send it. Until then, #5632 versus this session is the size-held-constant evidence.

No further derive stripping or crate split until (1) is in place: that is what turns a 50 s upload into a 0.4 s one for this artifact.
