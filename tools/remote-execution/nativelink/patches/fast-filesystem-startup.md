# Fast filesystem store startup

The `fast-startup` patches (`fast-filesystem-startup-core.patch`, `fast-filesystem-startup-store.patch`, and `fast-filesystem-startup-tests.patch`) remove the synchronous full-directory scan from `FilesystemStore` construction on the hub's critical startup path, persist a checksummed `EvictingMap` index across clean shutdowns, and subscribe to the process shutdown broadcast before building stores.

## Problem

Upstream `FilesystemStore` blocks construction until it walks every entry in `{content_path}`, runs per-entry `metadata()` syscalls, sorts all entries in memory by access time, and inserts them one by one into `EvictingMap`, building `cas_small`, `cas_large`, and `ac` one after another. Once ext4 `large_dir` allowed `cas-zstd-small-content-v1/d2` to grow past 10 million entries (over 12.7 million entries across all three hub stores), `set_open_file_limit` to `Ready` exceeded 60 seconds — tripping `hub_install.py`'s `/status` readiness check — and `getdents64` over fragmented HTree blocks alone accounted for ~40 seconds even before `fstatat`. Because `build_server` subscribed to `shutdown_tx` only after `store_factory` returned, a `SIGTERM` arriving before `Ready` had no receiver and stalled until systemd's 90-second `TimeoutStopUSec` killed the unit.

## Design

### Clean-shutdown persisted index (`{temp_path}/content.index`)

- `StoreManager` gains async shutdown hooks (`register_shutdown_hook` / `shutdown`), invoked by `build_server` on `SIGTERM`/`SIGINT` before dropping the server `ShutdownGuard`.
- Each `FilesystemStore` freezes content publishes behind an atomic flag plus an in-flight counter (`ContentMutationGate`) on shutdown, waits for in-flight `emplace_file` calls to finish, snapshots `EvictingMap` entries in MRU-to-LRU order, and writes `{temp_path}/content.index` atomically (`content.index.tmp`, `sync_all`, `rename`). `unref()` never takes that gate, so an upload that evicts or replaces under freeze cannot deadlock with shutdown. A completed cold scan may write that index in the background after signalling ready; shutdown cancels or ignores that write if a later mutation has already unlinked it, and reuses it only when it is still valid.
- The index header records a format magic and version, block size, next generation counter, entry counts, `lstat` directory fingerprints `(dev, ino, size, mtime, ctime)` for `{content_path}/{s2,d2,s,d}`, and a trailing 32-byte BLAKE3 checksum over the header and entry records (77-byte fixed digest records plus string-key records).
- On startup, `FilesystemStore` validates the directory fingerprints and BLAKE3 checksum from a single contiguous read and immediately unlinks `content.index` before returning, ensuring an unclean crash or `SIGKILL` after subsequent mutations forces a fresh scan on the next start.
- Stores above 4,096 entries return immediately and hydrate `EvictingMap` in background batches while a sorted lookup index serves $O(\log N)$ on-demand promotions (`has_with_results`, `get_part`, `get_file_entry_for_digest`, `update_file`) with zero `stat` syscalls, filtering keys removed before hydration completes.

### Non-blocking cold background scan and eviction watermark

- When `content.index` is absent or invalidated and `{content_path}` exceeds 4,096 entries, `FilesystemStore` returns ready immediately and scans `{s2,d2,s,d}` in the background.
- Each directory pass reads batches via `std::fs::read_dir`, sorts entries by `d_ino` (`DirEntryExt::ino`) to linearize inode-table reads, stats chunks across 4 blocking worker threads, and bulk-inserts discovered entries into `EvictingMap` without overwriting newer live entries.
- Until the background scan finishes, misses in `EvictingMap` wait on the scan's per-chunk progress (or its completion) instead of walking `{d2,s2}` themselves. `ColdScanTracker` records live inserts, replacements, and removals so the background scan cannot resurrect deleted or superseded entries. Uploads do not probe disk first: `record_superseded` already makes the scan retire older generations. `remove` records a tombstone while the scan is active and does not readdir. The scan retires only strictly older generations (`<`), records a deletion as the current `next_generation` rather than `u64::MAX`, and rebuilds LRU order from access times after the last chunk so eviction does not follow readdir order. Removals observed during hydration or the cold scan are forgotten when those passes finish, and a re-upload of a removed key is not deleted by the hydrator's post-insert cleanup.
- `{temp_path}/generation.watermark` persists a monotonic counter of nanoseconds since `2020-01-01T00:00:00Z`, floored at `MIN_BACKGROUND_GENERATION_FLOOR` (`1 << 40`). It seeds the file generation counter so blobs written during or across restarts always receive a generation newer than pre-existing files discovered from disk or `content.index`.

### Concurrent partition startup and early shutdown subscription

- `SizePartitioningStore` constructs `lower_store` and `upper_store` concurrently with `tokio::try_join!`.
- `build_server` subscribes to `shutdown_tx` at the beginning of startup so a `SIGTERM` received before `Ready` aborts cleanly instead of hanging until `SIGKILL`.

## Rollout

The patch ships inert until the repo owner approves the Buildkite **"Roll out NativeLink hub `<version>`?"** gate for a release carrying `fast-startup`. Merging does not restart the hub. `hub.json5`, `hub.env`, store paths, and CAS/AC namespaces are unchanged: `content.index` and `generation.watermark` live at the top of each store's existing `temp_path` (outside `{s2,d2,s,d}`, which `prune_temp_path` cleans on startup). The first start after upgrading runs the non-blocking cold background scan and reaches `Ready` in seconds; clean restarts after the scan completes load `content.index`. Rolling back to an earlier binary requires no cache wipe because earlier binaries ignore top-level metadata files in `temp_path`. The [side-by-side canary](../release/README.md#validate-the-candidate-before-review) applies before review.
