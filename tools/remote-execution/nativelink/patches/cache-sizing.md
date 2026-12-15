# Hub cache sizing metrics

The `cache-sizing` hub patch extends NativeLink's existing `cache_metrics`
wrapper and eviction map. It uses the existing OTLP collector and Prometheus
scrape; there is no event log or per-digest metric label. The wrappers sit below
zstd, so compressed wire forwarding and the 1 MiB routing threshold are preserved.
The store labels are `cache_type="cas_small"`, `"cas_large"`, and `"ac"`.

The exporter no longer watches renames or walks blob directories. An unref can
mean LRU removal, same-key replacement, or a losing concurrent upload; filesystem
events cannot distinguish them. The old `nativelink_hub_cas_evicted_*`,
`cas_oldest_*`, `cas_inserted_*`, `cas_content_bytes`, and `cas_scan_*` series are
replaced by the native measurements below, not aliased to their former meanings.
No alert used the removed eviction estimates; the disk-full alert still measures
the filesystem itself. Dashboard queries migrate with the exporter.

## Definitions

Native OTLP names use dots; the existing collector exposes them as the following
Prometheus names. Counters reset when the hub restarts. Sizes are bytes, times are
seconds, and all counters count operations observed since startup, not unique
digests over the process lifetime.

| Prometheus metric                                                              | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nativelink_hub_store_events_total{event,reason}`                              | Committed inserts; removals classified as `lru`, `replaced`, `expired`, or `explicit`; dropped duplicate uploads classified as `byte_identical` or `generation_race`. Replacement removes one resident generation and inserts another. Only the policy eviction loop records `lru`.                                                                                                                                                                                       |
| `nativelink_hub_store_event_bytes_total{event,reason,representation}`          | Bytes associated with the same events. `logical` is digest payload size for CAS and serialized ActionResult length for AC; `stored` is file length, including the zstd envelope; `allocated` is file length rounded to NativeLink's configured block size (4 KiB here).                                                                                                                                                                                                   |
| `nativelink_hub_store_inserted_size_bytes_{bucket,sum,count}{representation}`  | Histogram of committed insertion sizes, by logical and stored size. Includes replacements; excludes rejected duplicate uploads and discovery of existing files at startup. Histogram buckets are cumulative.                                                                                                                                                                                                                                                              |
| `nativelink_hub_store_inserted_bucket_bytes_total{representation,size_bucket}` | Byte-weighted insertion distribution in **disjoint** size categories. Summing categories gives inserted bytes for that representation.                                                                                                                                                                                                                                                                                                                                    |
| `nativelink_hub_store_reads_total{operation,result,size_bucket}`               | Native has/get results per key: `hit`, `miss`, or `error`. Misses are classified using the requested digest's `size_bytes`. CAS observations are below zstd and include internal completeness reads. Empty CAS blobs synthesized by zstd never reach the physical store. AC `has`/`get` include completeness checking; `storage_has`/`storage_get` separately measure the underlying AC files.                                                                            |
| `nativelink_hub_store_read_requested_bytes_total`                              | Digest bytes requested for those outcomes, **not** bytes transferred. AC digest size describes the Action key, even on hits; the serialized ActionResult has a different size. Non-digest keys without a known size use the `unknown` category and contribute no guessed bytes.                                                                                                                                                                                           |
| `nativelink_hub_store_lru_age_seconds_{bucket,sum,count}{since}`               | Age at actual LRU removal, since `access` or `insert`. Access age comes from the map's last access, including has, not a post-rename filesystem stat. Startup recency is seeded from filesystem atime, which can overstate idle time under relatime; subsequent has/get operations update it in memory. Insertion time uses the file's persisted modification time. Ages are observations at removal and do not keep growing after it. No evictions means no age samples. |
| `nativelink_hub_store_reinsert_delay_seconds_{bucket,sum,count}`               | First successful reinsert within 24 hours of a tracked LRU removal. Cumulative histogram boundaries give counts within 1/5/15 minutes and 1/3/6/12/24 hours. Subsequent replacements and rejected uploads do not count.                                                                                                                                                                                                                                                   |
| `nativelink_hub_store_reinsert_bytes_total`                                    | Logical bytes in those reinserts.                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `nativelink_hub_store_eviction_history_truncated_total`                        | Unexpired records displaced from the 100,000-key per-store history. History resets on hub restart. This bounds memory; after truncation, reinsertion and confirmed completeness-eviction counts are lower bounds. No digest label or unbounded history is exported.                                                                                                                                                                                                       |
| `nativelink_hub_store_ac_incomplete_total{reason}`                             | ActionResult checks rejected because an output or Tree is absent, once per result/check. `eviction_confirmed` means a missing output is in its CAS leaf's retained LRU history; `missing_outputs` is unconfirmed absence. Missing AC records and backend errors are excluded. Repeated reads can count the same invalid result again; this is not a unique-key count and does not delete AC data.                                                                         |
| `nativelink_cache_entries`                                                     | Current resident map keys, seeded from NativeLink's existing startup inventory.                                                                                                                                                                                                                                                                                                                                                                                           |
| `nativelink_cache_size_bytes`                                                  | Current block-rounded resident file allocation, updated with map mutations. Excludes temporary/staging files, directory metadata and filesystem overhead. This is NativeLink's allocation accounting, not a fresh `st_blocks` census.                                                                                                                                                                                                                                     |
| `nativelink_hub_store_resident_bytes{representation}`                          | Current logical and stored bytes, also seeded once from the in-memory startup inventory. No extra filesystem walk.                                                                                                                                                                                                                                                                                                                                                        |
| `nativelink_hub_store_cap_bytes`                                               | Cap used by the running map, in block-rounded bytes.                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `nativelink_hub_store_time_to_cap_seconds`                                     | Exporter forecast: remaining block-rounded capacity / net fill slope over 30 minutes. Infinite while not growing, zero at/over cap, absent without enough native history. Retains `service_instance_id` across restarts.                                                                                                                                                                                                                                                  |
| `nativelink_hub_store_forecast_{up,timestamp_seconds,duration_seconds}`        | Availability and cost of the exporter's background Prometheus query (30-second interval, 5-second request timeout). Failed queries remove old forecasts.                                                                                                                                                                                                                                                                                                                  |
| `nativelink_hub_store_lru_unknown_insert_age_total`                            | LRU removals without a recoverable insertion time; excluded from the insertion-age histogram.                                                                                                                                                                                                                                                                                                                                                                             |

Size histogram boundaries and read categories share one source in the patch:
0, 4/16/64/128/256/512/768 KiB, 1 MiB minus one byte, exactly 1 MiB,
1.25/1.5/2/4/8/12/16/64/512 MiB, then infinity. Category labels are inclusive
upper bounds in bytes. The extra exact-boundary bucket distinguishes the largest
small-store entries from the smallest large-store entries. Aggregate hit ratios
sum hits and misses before division; averaging store percentages would overweight
quiet stores. Errors are shown separately and excluded from the ratio.

## Capacity and installation

The large cap is **3,200,000,000,000 bytes**, explicitly in `hub.json5`.
The obsolete `NL_HUB_CAS_LARGE_MAX_BYTES` environment variable no longer changes
this configuration, so a stale 3.4 TB value cannot preserve the unsafe ceiling.
The small cap stays 300 GB and AC stays 20 GB. NativeLink's pinned filesystem
store already accounts in 4 KiB blocks: `FileEntryImpl::len()` calls
`size_on_disk()`. The previous exporter conflated file length with allocation.

A conservative planning calculation for the observed 3.937 TB volume is:
3.937 TB - 0.460 TB small reserve - 0.110 TB AC reserve - 0.167 TB temporary/free
reserve = **3.200 TB large**. The small/AC reserves round up
`300 GB × 4096 / 2700 ≈ 455.1 GB` and `20 GB × 4096 / 770 ≈ 106.4 GB`.
Because NativeLink's caps already count blocks, these planning reserves leave
additional margin; they are not additional live quotas. Distribution changes,
retained namespaces and other writers still require the normal disk preflight.
The actual three caps sum to 3.52 TB, leaving about 417 GB before other users.

This ships inert until the owner installs the verified hub release bundle in a
maintenance window. **A hub restart is required** for the new native metrics,
wrapper configuration and lower cap. Install `hub/nativelink`, `hub/hub.json5`,
`hub/worker-slots-exporter.py`, and `hub/store_sizing.py` together, restart the
exporter. Dashboard/alert definitions publish through the existing main-branch
Buildkite path after merge; the new sizing panels remain empty until the owner
installs the hub bundle. Whole-volume usage and health panels remain available. The helper uses loopback Prometheus by default;
`NL_HUB_PROMETHEUS` can name another Prometheus base URL when stores move hosts.
Keep existing content directories. The namespace-empty checks in the original
zstd migration apply to that initial migration, not to this metrics update.

The native patch tests exercise the eviction map through a real OTLP exporter,
including replacements, rejected uploads, LRU eviction and reinsert history.
Pure history tests cover expiration, capacity loss and boundary categories.
The Python exporter tests exercise statvfs-only collection, API responses and
failure recovery. The release's existing transport, filesystem, completeness
and compressed wire suites run with the changed hub configuration. The normal
side-by-side hub canary remains required before live installation.
