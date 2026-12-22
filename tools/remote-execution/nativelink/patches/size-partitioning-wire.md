# Size partitioning wire passthrough

> Historical implementation note: the patch files and per-role version markers described here are retired. Current builds use the unified [spinyfin/nativelink fork](https://github.com/spinyfin/nativelink/blob/v1.8.6-spinyfin/SPINYFIN_PATCHES.md); no local patches are applied. The behavior and metric definitions below remain reference material.

`size-partitioning-wire.patch` is a local extension applied after the four [zstd at-rest patches](zstd-at-rest.md) from upstream #2641, pinned to NativeLink 1.8.6 commit `37f3b206a8e6d55613abae2b18a0665fff24e096`. It adds the hub-only `size-partitioning` version suffix. The patch is checked in; no floating patch download occurs during builds. Retire it when a pinned upstream release supplies equivalent routing and tests.

The servers query the top-level store for `WireCompressionStore` before processing individual digests. `SizePartitioningStore` exposes that capability only if both children support it, then forwards all four operations to the child selected by the logical digest size: strictly below the threshold selects lower; equality selects upper. Compressed byte length never selects the route. Mixed-capability configurations retain the servers' existing decode/encode fallback. Transforming wrappers remain unable to expose this capability implicitly; no generic `inner_store` downcast is added.

Health registration also forwards to both children in distinct namespaces, retaining the filesystem probes through both wrapper layers.

The patch adds regression tests to the existing zstd suite for both routes and the exact threshold, streaming and batch upload/read, identity fallback, mixed-capability children, and both health probes. Concatenated frames encoded at different levels must survive byte-for-byte, so re-encoding cannot accidentally pass. Highly compressible upper-partition data also proves routing uses the digest size. `build-worker.sh` runs the zstd and size-partitioning suites before publishing the hub. The repository's `hub_compression_test` applies the whole recipe twice against the checksum-pinned archive and verifies the patched source and version; this preparation test does not execute Rust tests. Rust execution belongs to the release build gate.

See the [release procedure](../release/README.md#hub-zstd-cas-rollout) for disk preflight, cold partitions, rollback and owner-only retirement of old namespaces.
