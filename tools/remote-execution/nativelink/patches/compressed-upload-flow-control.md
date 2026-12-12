# Compressed upload connection starvation

`compressed-upload-flow-control.patch` applies after `size-partitioning-wire.patch` to NativeLink 1.8.6 (`37f3b206a8e6d55613abae2b18a0665fff24e096`). It adds the hub-only `compressed-flow` version marker. Worker builds are unchanged.

## Root cause

The zstd store admits four staged uploads per partition. An admitted upload holds its slot while consuming its compressed ByteStream body. Other uploads wait for a slot and eventually stop consuming their bodies when the bounded forwarding channel fills. This is intentional store backpressure, but it interacts badly with the pinned Hyper defaults: each HTTP/2 stream can retain 1 MiB, the entire connection also has only 1 MiB, and up to 200 streams share it.

Queued uploads can therefore retain all connection receive credit. The admitted uploads cannot receive their remaining bytes, so they cannot finish and release the staging slots. This is a circular wait, not a missing first WriteRequest. The wrapper retains and delivers the first message once. Requests blocked before their first complete message can fail at `WriteRequestStreamWrapper::from`; partially delivered requests fail inside `write_compressed` after the client cancels them.

[Build 34961](https://buildkite.com/flunge/mono/builds/34961) records 60-second `DEADLINE_EXCEEDED` failures from `ByteStreamUploader`, before the bulk-transfer failure. An isolated HTTP/2 reproduction with the old patches and 32 concurrent uploads stopped transferring after roughly two seconds and failed its 20-second deadline. Its trace showed queued stream data retaining connection credit until cancellation. The final regression also failed its full one-minute deadline when only the old 1 MiB stream/connection windows were restored. The same workload completed with the corrected flow-control defaults. The supplied production errors alone do not identify a lost-message bug; this reproduction identifies the transport/store deadlock that produces the upload deadline failures.

## Fix and bounds

The hub patch uses a 65,535-byte per-stream receive window, a 32 MiB connection receive window, and an explicit 200-stream limit. All streams together can retain less than 12.5 MiB of receive credit, below half the connection budget. This leaves headroom for active streams and for batched WINDOW_UPDATE notifications even while store admission pauses other streams. The staging semaphore, upload-size limits, timeouts, zstd validation and stored-frame passthrough stay intact. No retry or compression downgrade is involved.

These are shared `HttpServerConfig` defaults used by both the real listener and the HTTP/2 service-test harness. Explicit advanced HTTP settings remain supported; tune the stream window, stream count and connection window together, keeping the connection window above twice their product. Adaptive-window overrides replace the static window policy and need their own canary coverage. The smaller per-stream window can affect throughput on high-latency links; the required real-build canary checks the actual hub network before promotion.

## Regression and release gate

`hub_compressed_bytestream_round_trip` lives in `//nativelink-service:integration_tests/bytestream_server_test_test`, already mandatory in both Linux verification and release builds. The recipe copies the checked-in `hub.json5` into the upstream test's declared compile data; there is no second hand-maintained store configuration. The recipe identity includes this config, and reused-source verification checks its exact bytes.

The test builds both zstd/filesystem partitions and AC from that config in a temporary directory, enables compression from its capabilities configuration, and uses a real tonic client and HTTP/2 server over a duplex transport. It performs 32 concurrent 512 KiB/2 MiB poorly compressible uploads, exceeding both partitions' four staging slots and filling the old connection window. It also covers tiny single-message compressed uploads and logical sizes immediately below, at and above 1 MiB, whose compressed frames are smaller than the partition threshold. Every write checks the committed compressed byte count, byte-for-byte compressed read-back, and identity read-back.

The request shape follows Bazel 9.1's [Chunker](https://github.com/bazelbuild/bazel/blob/9.1.0/src/main/java/com/google/devtools/build/lib/remote/Chunker.java) and [ByteStreamUploader](https://github.com/bazelbuild/bazel/blob/9.1.0/src/main/java/com/google/devtools/build/lib/remote/ByteStreamUploader.java): 16 KiB chunks of a streaming zstd frame, uncompressed digest size in the resource name, the name only on the first request, compressed-byte offsets, `finish_write` on the last request and a half-close. This service regression does not replace the [mandatory owner-run canary](../release/README.md#install-and-observe) using a real CI build and test worker.
