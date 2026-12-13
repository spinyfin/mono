# Native-leaf test compile comparison

This measurement supplements the [native-leaf experiment](../designs/shorten-the-boss-engine-s-rust-build-critical-path.md#native-leaf-ci-experiment-partial) from [#4748](https://github.com/spinyfin/mono/pull/4748). Its scope is the Rustc action digests and cache outcomes for `runtime_test_support` and `engine_lib_test`, with keychain and app as positive controls.

## Source and configuration

The parent is `3452cfb9417a59363dd778787be2f4053a16dfc7`; the leaf edit is `d38658ba95395f9a00b880132fe9884c300af3f7`. `jj diff --from 3452cfb9417a --to d38658ba9539` contains exactly two added crate-doc lines in `tools/boss/keychain/src/lib.rs`. No manifests, toolchains, build rules, or runtime sources differ.

The compared `bazel-build-test` jobs use Linux amd64, `k8-fastbuild`, Bazel 9.3.3, Rust 1.99.0, `--config=ci-strip`, and `--@rules_rust//rust/settings:pipelined_compilation=true`. Their remote platform is `OSFamily=linux`. The ordinary build phase builds `//...` excluding the macOS app and installer, with the Rust Clippy aspect and `--output_groups=+clippy_checks`; the following phase uses `bazel test`. The standard cache, optimization, remote-execution, and queue settings are unchanged. No cache was cleared or disabled, and no queue override was supplied.

## Attempts

- [35284](https://buildkite.com/flunge/mono/builds/35284) is the original leaf-edit observation on `empiricist-2`. It executed both requested Rustc actions, but originally had no Linux parent baseline to compare with.
- [35679](https://buildkite.com/flunge/mono/builds/35679) was an API request for the parent on `main`. That selected release verification rather than branch verification. It was canceled before the release job ran; it is not a completed baseline or a timing sample. Its partial verification activity may have warmed shared caches.
- [35680](https://buildkite.com/flunge/mono/builds/35680) requests the exact parent SHA on the original experiment branch. `bazel-build-test` ran on `ethicsgradient-1`.
- A leaf-edit build creation request failed with `TLS handshake timeout` (exit 3). A subsequent build-list read confirmed no new build before retrying.
- [35684](https://buildkite.com/flunge/mono/builds/35684) requests the exact leaf-edit SHA on the same branch. `bazel-build-test` ran on `empiricist-2`, after the baseline build had started. The builds overlapped; this is not an isolated serial performance experiment.

The API requests create new ordinary builds; they do not retry passed jobs. The parent is older than the original leaf-edit observation, but the new parent build ran later in wall-clock time. Cache outcomes therefore describe each observation's actual cache state, not a pristine cold-to-warm transition.

## Reading the evidence

Use each build's `bazel-build-test` job and its `bazel-execlogs/<job-id>/02-build.bin.zst` artifact, not `mac-app-build`. The latter does not build the two requested test targets. List artifacts with `bk artifacts list <build> -p flunge/mono -j <job-id> -o json` and retrieve the selected UUID with `bk artifacts download <artifact-id>`.

The compact log is a Zstandard-compressed stream of length-delimited `ExecLogEntry` protobuf messages, defined in [Bazel 9.3.3 spawn.proto](https://github.com/bazelbuild/bazel/blob/9.3.3/src/main/protobuf/spawn.proto). Select `spawn` entries with `mnemonic = Rustc` and the exact target label. Read `digest.hash`, `runner`, `cache_hit`, `exit_code`, `platform`, and `args`. The hashes are remote action-cache digests, not aquery action identifiers or output-file hashes. Persistent action-cache hits can be absent from a spawn log; absence alone is not evidence of a disk or remote cache hit.

## Observed Rustc actions

All rows below are Linux `k8-fastbuild` Rustc spawns with exit code 0. The argument arrays and execution-platform properties match across the parent and leaf-edit logs for every listed target. Each requested test target occurs exactly once in each build log. Runtime and both test targets are under `//tools/boss/engine/core`; the controls are `//tools/boss/keychain:keychain` and `//tools/boss/engine/app:app`.

| Target                 | Parent 35680 digest                                                | Leaf edit 35284 / replay 35684 digest                              |
| ---------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------ |
| `runtime_test_support` | `c39d287d163122c6be56048d4624d58a6c9e337bba9e04b7c9c4ae800ef3caeb` | `c39d287d163122c6be56048d4624d58a6c9e337bba9e04b7c9c4ae800ef3caeb` |
| `engine_lib_test`      | `f8da34e8b43f3a9f912273aafbe15aa346ad2da434fc70bd248195e5e96326a5` | `f8da34e8b43f3a9f912273aafbe15aa346ad2da434fc70bd248195e5e96326a5` |
| `keychain`             | `e5e7d9da049678daaffd9f6ea8889d3fbefdeb5d075dfae578a53fe348ea4d7d` | `0908bbff3d9e6b58b5a615e4eb7f49631984f6d4bbc0488d7d1cbf05de3ad952` |
| `app`                  | `1834e05df4947de0f47d06f0bc650a562769647582fb9425a310633b8c0bd28b` | `2b1a501792ed973cab5a528e998ad36e47c28c41cf8c5ddb8594cc5cc13b7441` |
| `runtime`              | `e83d96118a34658178d995a7e60917f5e3fcde1c0df12df7dd0302a30d030d39` | `e83d96118a34658178d995a7e60917f5e3fcde1c0df12df7dd0302a30d030d39` |

| Target                 | Parent 35680 runner / cache_hit            | Original leaf 35284 runner / cache_hit | Leaf replay 35684 runner / cache_hit |
| ---------------------- | ------------------------------------------ | -------------------------------------- | ------------------------------------ |
| `runtime_test_support` | disk cache hit / true                      | remote / false                         | disk cache hit / true                |
| `engine_lib_test`      | disk cache hit / true                      | remote / false                         | disk cache hit / true                |
| `keychain`             | disk cache hit / true                      | remote / false                         | disk cache hit / true                |
| `app`                  | disk cache hit / true; then remote / false | remote / false                         | disk cache hit / true                |
| `runtime`              | disk cache hit / true; then remote / false | remote / false                         | disk cache hit / true                |

**Result:** the two-line native edit changes keychain and app action digests but leaves `runtime_test_support`, `engine_lib_test`, and runtime unchanged. Both requested targets are observed disk-cache hits in the new parent/leaf pair. The original Linux leaf executions used those same keys, so they cannot be attributed to invalidation by the native comment. Their earlier cache misses do not by themselves identify why those keys were unavailable then.

The parent log records a disk-cache hit followed by remote execution for runtime and app under each target's identical digest. These are retained as separate observations, not collapsed into a single cache hit or attributed to changed source. Neither requested test target has such a duplicate. The compact logs alone do not explain the same-key replay.

## Artifact inventory

Each artifact below is `02-build.bin.zst`. The downloaded bytes were checked against the Buildkite SHA-1 metadata.

| Build | Job UUID                               | Artifact UUID                          | Compressed-file SHA-1                      |
| ----- | -------------------------------------- | -------------------------------------- | ------------------------------------------ |
| 35680 | `01a26d51-f3df-43ee-bc52-37d1dbead98f` | `01a26d5f-ed23-4876-bc81-4c7e94f324f4` | `b6d825325af836162329ad555b553d481eadf1de` |
| 35284 | `01a26890-bb32-4572-bd7c-6234d83b7574` | `01a268a2-06e8-4bd4-a5c9-011903f29e27` | `8003f1b2c3a2fb98565e65838d660bb80e28900f` |
| 35684 | `01a26d54-bdbd-4323-aeb6-2dfdf8903e88` | `01a26d56-2411-4f1d-b37d-64b38cc62277` | `a3871e7f7b46c2d11849b590ba37e356d514a112` |

## Timing and test outcomes

| Linux bazel-build-test | Build elapsed / critical path | Test elapsed / critical path | Whole job |
| ---------------------- | ----------------------------: | ---------------------------: | --------: |
| Parent 35680           |          490.471 s / 488.30 s |         412.897 s / 408.49 s | 914.895 s |
| Original leaf 35284    |          615.264 s / 609.20 s |         479.200 s / 246.26 s |  1130.4 s |
| Leaf replay 35684      |            72.931 s / 68.27 s |             5.060 s / 1.42 s |  90.850 s |

Both new Linux jobs passed: 321 test targets passed and 7 were skipped by the existing test configuration. The parent executed 2 of 328 tests; the replay executed 0 of 328, reusing cached results. These jobs do not establish a fresh 90-second native-leaf build. The parent exceeds 480 seconds even in its compile phase, and this measurement does not satisfy the broader latency acceptance gate.

## Interpretation limits

The replay is intentionally cache-preserving. A matching target digest with a recorded cache hit can establish reuse of that action; a wholly cached no-change replay cannot establish fresh native-edit latency or meet the design's three-observation acceptance requirement. The original leaf-edit execution remains visible alongside the replay, so the evidence does not erase its slow outcome.

## Independent CI failure

Build 35680's `mac-app-build-branch` job `01a26d52-0347-4497-91b5-7ea58ec0a1aa` exited 1: `//tools/boss/app-macos:BoardResponsivenessTests` failed `testInputDuringSnapshotStream` at `BoardResponsivenessTests.swift:153`, observing 13 body evaluations against the maximum of 9. Twenty-four other macOS test targets passed. This is an unrelated, nontrivial failure reproduced on the unmodified parent SHA, before either the native comment edit or this report. Diagnosing the view-update timing requires a separate UI investigation; changing its assertion is not part of measuring Rustc cache keys. It does not invalidate the Linux compile-log comparison, and the baseline build must not be described as wholly green.

The leaf replay's macOS job `01a26d54-db9f-485e-9bc3-7dd2862b49dc` passed: all 25 app test targets and all 10 packaging test targets passed, executing 2 targets in each phase. This passing observation does not erase the parent failure or establish its cause.
