# Mac worker disk budget: evidence and rollout

The [host budget table](README.md#disk-budgets-to-install) accounts for the indexed CAS, executable variants, concurrent work, Buildkite output bases and the rest of the host. This change ships inert until the repo owner installs the config/plist and Grafana rules below. It needs no new worker binary and performs no live cleanup automatically.

## APFS measurement: executable variants share blocks

The earlier `du -sk` snapshot (39,229,324 KiB content and 38,926,520 KiB content.exec) is **not** evidence of 80 GB physical use. The pinned NativeLink [filesystem source](https://github.com/TraceMachina/nativelink/blob/37f3b206a8e6d55613abae2b18a0665fff24e096/nativelink-store/src/filesystem_store.rs) uses `std::fs::copy` in `create_executable_variant`. On macOS this first attempts an APFS clone. The variant remains read-only, so chmod, fsync and rename do not create another full set of data blocks. The executable-remover comment bounds file sizes, not physical APFS allocation. The local clonefile patch also shares executable inputs staged into action directories.

Read-only SSH measurements on rascal on 2026-12-06 used `nativelink/worker_disk_usage.py`, which requests `ATTR_CMNEXT_PRIVATESIZE` through `getattrlist` and deduplicates hardlinked inodes within each tree:

| Path                                           | Allocated bytes (du-like) | Private bytes  |
| ---------------------------------------------- | ------------------------- | -------------- |
| `store/content`                                | 39,918,858,240            | 81,580,032     |
| `store/content.exec`                           | 39,845,662,720            | 0              |
| `work`                                         | 6,215,458,816             | 46,333,952     |
| `/private/var/tmp/bazel_darwin_ci_output_base` | 24,301,862,912            | 24,163,745,792 |
| `~/Library/Caches`                             | 17,499,549,696            | 15,283,654,656 |

Zero private variant bytes means that a second 40 GB of physical consumption cannot be inferred. The 40 GB planning envelope still reserves 18 GB each for content and variants, plus 4 GB transient writes (10.5 + 10.5 + 4 GB on zakalwe); sharing may make actual consumption lower. Private bytes exclude shared extents from **all** members of a clone family; summing private bytes does not recover that family's physical total. Allocated bytes can count the shared extents again. Use `df` and `diskutil apfs list` for volume/container capacity. These were live, sequential scans, not an atomic or drained snapshot; three files vanished during arbitrary's scan, reported explicitly.

## What occupies the disks

The same read-only sweep returned these decimal GB values. Data used/free are `df -k /System/Volumes/Data` values multiplied by 1024. Free space is constrained by the shared container; Data used omits sibling volumes.

| Host        | Data used | Available | CI output base private | Library caches private |
| ----------- | --------- | --------- | ---------------------- | ---------------------- |
| anaplian    | 285.4     | 183.8     | 26.74                  | 66.51                  |
| skaffen     | 317.3     | 151.9     | 54.60                  | 62.70                  |
| arbitrary   | 154.5     | 42.3      | 24.74                  | 17.80                  |
| determinist | 164.4     | 46.8      | 20.20                  | 16.64                  |
| rascal      | 149.5     | 49.2      | 24.16                  | 15.28                  |
| zakalwe     | 202.6     | 0.12      | 21.93                  | 31.32                  |

Rascal's `diskutil apfs list` independently showed 195.1 GB consumed of a 245.1 GB container: Data 148.8 GB, System 13.8 GB, Preboot 10.1 GB, Recovery 2.0 GB, VM 3.2 GB and **17.1 GB on `/Volumes/ssd`**, which is a quota-limited sibling volume on that same internal disk. The 40 GB quota is not another physical disk. Data has no snapshots. The old CAS and work `du` sum overstates allocation, but output bases, caches and sibling volumes are substantial real consumers outside CAS eviction. The README planning table uses whole-container allocation, including sibling cache volumes, then adds conservative work/temp reserves and the free-space target. It exposes shortfalls on all four small Macs instead of forcing their current usage into invented OS/cache allowances. The large Macs have separate 4 TB external cache containers; their internal baselines were 310.7 and 343.1 GB.

Zakalwe's internal container was genuinely full: 245.0 of 245.1 GB used, including 202.6 GB Data and 17.2 GB VM, with no Data snapshots. Its current NativeLink data tree reported 49.88 GB allocated but only 0.293 GB private, consistent with its 25 GB content cap and shared variants. Other measured consumers were the 21.93 GB private output base, 31.32 GB private caches, two Xcode apps (7.35 GB `du` combined), and `/Library/Developer` (23.87 GB `du`, including a mounted 18.08 GB simulator image; do not add the mounted image again). These are independent pressures; shrinking CAS cannot substitute for managing them.

The current snapshot does not reproduce rascal's earlier full-disk event, and there is no historical clone-aware inventory identifying which path grew then. Do not claim that variants, a work-directory leak or ignored environment substitution caused it. What is established is shared-container competition from build output, caches and system/tooling volumes, plus missing disk-headroom alerting. The store budget splits the existing 40/25 GB envelope into content, executable variants and reserve, preserves all 10/12 action slots, budgets work at 2 GB per slot, includes sibling volumes, and adds headroom/missing-monitoring alerts. No limit is raised and no concurrency setting changes. The conservative pre-rollout shortfalls are 22.5 GB on arbitrary, 17.5 GB on determinist, 14.0 GB on rascal and 67.9 GB on zakalwe. The split does not guarantee that these disks fit: measure reclaimed space and remaining pressure rather than cutting slots.

## Reproduce the read-only inventory

On each Mac, from an absolute checkout path, run:

```sh
REPO=/absolute/path/to/mono/tools/remote-execution
PLIST="$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
DATA=$(/usr/libexec/PlistBuddy -c 'Print :EnvironmentVariables:NL_WORKER_DATA' "$PLIST")
df -k /System/Volumes/Data "$DATA" /Volumes/ssd
diskutil apfs list
diskutil apfs listSnapshots /System/Volumes/Data
/usr/bin/python3 "$REPO/nativelink/worker_disk_usage.py" \
  "$DATA/store/content" "$DATA/store/content.exec" "$DATA/work" \
  /private/var/tmp/bazel_darwin_ci_output_base "$HOME/Library/Caches"
```

The helper reads metadata only, never opens blob contents or writes host data, and fails on permission/unsupported-attribute errors rather than reporting a partial total. It reports files that disappear during a live scan. For attribution at a new incident, preserve these outputs and worker logs before any cleanup, then repeat after draining jobs/actions. Check every APFS sibling and quota, not just the root volume. Do not run a broad scan of private application state.

## Owner-run rollout on each Mac

The inspected live plists have the intended slot counts. Installing the store split requires the config and rendered plist together, followed by a worker restart; provisioning alerts alone does not. The following procedure preserves every existing slot count. If installation is needed, start with rascal, then arbitrary, determinist, anaplian, skaffen and zakalwe. Pause new Buildkite jobs on the host and wait for its jobs and remote actions to finish before stopping the worker. For zakalwe, restore internal-disk headroom first: it had less than 1 GB free at inspection. Inspect and deliberately retire only owner-selected unused build/source trees or old rollback copies after confirming their paths and that no process uses them; this runbook does not authorize deleting any of them. Do not enable new work while the host remains below its reserve.

Use an absolute path to a checkout containing this change, on the host's internal disk. These commands preserve the host's addresses, data path, binary and other launchd settings. The renderer writes a candidate to a staging file; review it before the install. Do not redirect it over the input plist.

```sh
REPO=/absolute/path/to/mono/tools/remote-execution
PLIST="$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
STAGE=$(mktemp -d "$HOME/nativelink-budget.XXXXXX")
/usr/bin/python3 "$REPO/nativelink/worker_disk_budget.py" --plist "$PLIST" > "$STAGE/worker.plist"
plutil -lint "$STAGE/worker.plist"
diff -u "$PLIST" "$STAGE/worker.plist"
DATA=$(/usr/libexec/PlistBuddy -c 'Print :EnvironmentVariables:NL_WORKER_DATA' "$PLIST")
WORKER_HOME=$(/usr/libexec/PlistBuddy -c 'Print :EnvironmentVariables:NL_WORKER_HOME' "$PLIST")
df -k / "$DATA" /private/var/tmp/bazel_darwin_ci_output_base "$HOME/Library/Caches"
du -sk "$DATA"/store/* "$DATA/work" /private/var/tmp/bazel_darwin_ci_output_base "$HOME/Library/Caches"
```

`diff` exits 1 when the intended changes exist. Confirm the store envelope remains 40000000000 (25000000000 on zakalwe), content is 18000000000 (10500000000 on zakalwe), or lower for an existing lower limit, and slots retain their exact current values (rascal stays at 10). Confirm the running binary is the patched 1.8.6 from the version section of the README. Once drained, install the config and plist together; the config uses NL_WORKER_CONTENT_MAX_BYTES for eviction. The renderer preserves an existing lower content limit and is idempotent.

```sh
cp -p "$PLIST" "$STAGE/original.plist"
cp -p "$WORKER_HOME/worker-macos.json5" "$STAGE/original.json5"
launchctl bootout "gui/$(id -u)/com.brianduff.nativelink"
install -m 644 "$REPO/nativelink/worker-macos.json5" "$WORKER_HOME/worker-macos.json5"
install -m 644 "$STAGE/worker.plist" "$PLIST"
launchctl bootstrap "gui/$(id -u)" "$PLIST"
launchctl print "gui/$(id -u)/com.brianduff.nativelink"
tail -n 80 "$HOME/Library/Logs/nativelink/nativelink.log"
df -k / "$DATA"
du -sk "$DATA"/store/* "$DATA/work"
```

Verify connection to the hub and the existing offered slots in NativeLink Workers before resuming the host's agents. Observe content/variant private sizes, work and `df` through a normal four-job build burst and again after actions finish. Indexed content should settle near its new content cap, and variants should share its blocks; temporary writes should drain and completed action directories should disappear. If they do not, keep the host paused and preserve the directory sizes/logs for diagnosis rather than raising limits. Compare each one-minute disk alert with df on its own volume; a 40 GB quota-limited cache volume with any data is already below the absolute reserve and will warn even when the container has room. Existing oversized stores may need time for normal eviction after restart; a single `du` during a write is not a hard-cap assertion.

If startup fails because of installation, keep the host drained, `launchctl bootout` the worker if it started, restore **both** files from `$STAGE`, then bootstrap again. Verify container and quota headroom before resuming production. Keep the backups until verification is complete.

For a new Mac, first fill the template's path/name/address placeholders, then run this renderer against that plist before installing it. An unknown host is rejected until it has a reviewed budget in `worker_disk_budget.py` and the README. Copying the template directly is insufficient for zakalwe's smaller cap.

## Owner-run monitoring rollout on headcrash

The existing Mac node_exporters already expose `node_filesystem_avail_bytes` and `node_filesystem_size_bytes`; no exporter restart is needed. The rules reuse the existing NativeLink folder, Prometheus datasource and receiver. This provisions alerts only, not an external notification destination.

```sh
REPO=/absolute/path/to/mono/tools/remote-execution
python3 "$REPO/grafana/preview-volume-alerts.py" "$REPO/grafana/alerting/nativelink-volumes.yaml" http://localhost:3000
sudo install -o root -g grafana -m 640 "$REPO/grafana/alerting/nativelink-volumes.yaml" /etc/grafana/provisioning/alerting/nativelink-volumes.yaml
sudo systemctl restart grafana-server.service
curl -fsS http://localhost:3000/api/health
curl -fsS http://localhost:3000/api/v1/provisioning/alert-rules
curl -fsS http://localhost:3000/api/prometheus/grafana/api/v1/rules
```

The preview uses Grafana's evaluator without saving rules or sending notifications: healthy space, both threshold boundaries, low absolute space, low percentage, zero space, failed scrape and missing filesystem metrics. Confirm the two disk rules appear after reload, and inspect each host/mount in Grafana. A warning on an already-full disk is expected; resolve the disk pressure, not the threshold. Missing metrics must alert rather than treating a healthy latency probe as proof of free space.
