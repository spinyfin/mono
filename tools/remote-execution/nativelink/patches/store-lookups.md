# Per-store lookup counts

> Historical implementation note: the patch files and per-role version markers described here are retired. Current builds use the unified [spinyfin/nativelink fork](https://github.com/spinyfin/nativelink/blob/v1.8.6-spinyfin/SPINYFIN_PATCHES.md); no local patches are applied. The behavior and metric definitions below remain reference material.

The `store-lookups` patch counts, separately for the small CAS, the large CAS and the action cache, how often a lookup finds what it asked for and how many bytes the hits return. The counts are taken where the store answers the lookup and go out through the existing OTLP collector. Nothing is inferred from eviction or occupancy.

The existing `cache.operations` metric of the `cache_metrics` wrapper is left as it is. It cannot answer this question: it files existence checks and content reads under one `read` operation, and the action cache's completeness check reads an entry once to check it and again to serve it, counting an entry that is never served as a hit.

## Metric definitions

| Prometheus metric                                              | Meaning                                                                               |
| -------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `nativelink_hub_store_lookups_total{cache_type,lookup,result}` | Keys looked up. `lookup` is `exists` or `read`; `result` is `hit`, `miss` or `error`. |
| `nativelink_hub_store_served_bytes_total{cache_type}`          | Bytes returned by reads that hit. Existence checks and misses add nothing.            |

`cache_type` is `cas_small` (digests under 1 MiB), `cas_large` (all other digests) or `ac`. Cardinality is fixed: 3 stores × 2 lookups × 3 results = 18 lookup series and 3 byte series per hub process. No digest, instance, platform or client label is added. All series start at zero when the store is built and reset when the hub restarts.

## What is counted

**CAS `exists`** is one per key of an existence check. It includes clients' `FindMissingBlobs` batches, the action cache's check that a result's outputs are still present, the check an `Execute` request makes before queueing, and `ByteStream` upload status queries. A batch of a thousand keys is a thousand lookups, which is why these are kept apart from reads.

**CAS `read`** is one per blob whose content the hub asked the store for: `ByteStream.Read`, `BatchReadBlobs`, and the hub's own reads of actions, commands and output trees.

**CAS served bytes** are stored bytes, which are zstd-compressed. A compressed download sends about that many bytes; an identity download sends more, because the hub decompresses on the way out. A partial identity read still fetches the whole stored blob and counts it.

**Action cache `read`** is one per `GetActionResult`, with the answer the client gets. A `hit` returned the result. A `miss` is an absent entry, or a stored one whose outputs are no longer all in the CAS. The extra reads the completeness check makes internally are not counted. Served bytes are the size of the returned `ActionResult` entries, not of the outputs they name.

**Not counted:** writes, health checks (which go to the filesystem store directly), and the zero-byte blob, which the compression layer answers without consulting the store.

`error` is a lookup that failed for a reason other than absence. A hit rate is `hit / (hit + miss)` and leaves errors out; the count panels show them.

## Rollout

The patch ships inert until the repo owner approves the Buildkite hub rollout for a release whose version includes `store-lookups`. Merging does not restart the hub. No configuration, store path or cache key changes, so the rollout needs no new namespace and rollback needs no cache action. The dashboard panels stay empty until the patched hub runs, and again after a rollback. The [side-by-side canary](../release/README.md#validate-the-candidate-before-review) applies to this build as to every hub change.

The behaviour test `hub_store_lookups_test` builds the stores and services from `hub.json5`, drives hits and misses through `FindMissingBlobs`, `ByteStream`, `BatchReadBlobs` and `GetActionResult` against each store, and checks every counter.
