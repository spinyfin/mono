# Zstd at-rest CAS backport

> Historical implementation note: the patch files and per-role version markers described here are retired. Current builds use the unified [spinyfin/nativelink fork](https://github.com/spinyfin/nativelink/blob/v1.8.6-spinyfin/SPINYFIN_PATCHES.md); no local patches are applied. The behavior and metric definitions below remain reference material.

Source: [TraceMachina/nativelink#2641](https://github.com/TraceMachina/nativelink/pull/2641), commit `0fc7ba343250d103dcba3a4458eb0b3c0c67ff7a`, compared with merge base `df7de0dca26a025064740283a8d8dc3718d7e89d`. The complete implementation, tests, examples, and documentation changes are carried on NativeLink 1.8.6 (`37f3b206a8e6d55613abae2b18a0665fff24e096`). There is no floating PR download during a release.

`build-worker.sh` applies the existing compressed-upload restart patch ([#2891](https://github.com/TraceMachina/nativelink/pull/2891)) and duration histogram patch first, then these four parts in order:

1. `zstd-at-rest-config.patch`: configuration, dependencies, build targets, examples, and upstream documentation.
2. `zstd-at-rest-store.patch`: zstd store, factory, channel/file helpers, and the explicit wire capability contract.
3. `zstd-at-rest-tests.patch`: all upstream store integration tests.
4. `zstd-at-rest-wire.patch`: ByteStream and CAS fast paths and their integration tests.

The series uses one version marker, `zstd-at-rest`; the other parts use the recipe's `-` marker. Splitting keeps each reviewable patch below the repository's file-size limit. All parts are hub-only.

Backport adaptations:

- Keep 1.8.6's zstd `0.14.3` dependency, upload recovery configuration, and newer store configuration fields. Initialize the added idle timeout in the current configuration and constructors; keep the deprecated configuration unchanged.
- Retain the existing restart-at-zero fix and regression test when adding the compressed store fast path.
- Exercise restart-at-zero with both the original store and the new zstd store. Strengthen the service read test with concatenated frames, so a same-level re-encode cannot accidentally satisfy byte equality.
- Keep the newer base's additional store examples; insert the zstd example and renumber following examples. Move the upstream compression documentation addition to `how-to/stores/compression.mdx`, where 1.8.6 keeps it.
- Preserve existing source headers and platform-specific build dependencies.
- Supply deployment examples in Bazel runfiles so upstream's example-parsing test executes locally and in the release recipe instead of returning early when the directory is absent.

The recipe runs upstream zstd store, ByteStream, CAS, configuration, store capability, LZ4 compatibility, and histogram suites before publishing the hub binary. `//tools/remote-execution:hub_compression_test` applies the complete recipe to a checksum-pinned 1.8.6 source archive without network access in the test, prepares it twice, and checks that unrelated files or edits are still rejected. The release suite checks that the hub artifact remains separate from the worker artifact and is covered by the bundle manifest.

The hub config now puts the [transparent size router](size-partitioning-wire.md) at `CAS_MAIN_STORE`, with a zstd store on each partition, upload recompression disabled, and separate filesystem namespaces. See the [release procedure](../release/README.md#hub-zstd-cas-rollout) before installing the binary or config.

- Local deviation from upstream #2641: `ZstdStore` forwards `register_health` to its backend (the upstream store leaves it as the no-op default). Without it, a filesystem CAS wrapped by the zstd store loses its content-directory probe, because the factory registers health only on the outermost store. `zstd_over_filesystem_registers_the_cas_health_probe` covers it. Drop this when upstream forwards health.
