# Mac worker disk budget: evidence and rollout

The [host budget table](README.md#disk-budgets-to-install) accounts for the indexed CAS, executable variants, concurrent work, Buildkite output bases and the rest of the host. The live content caps and slots are already the intended settings. Only the new Grafana alerts ship inert until the repo owner provisions them on headcrash. Disk reclamation remains owner-run. It needs no new worker binary and performs no live cleanup automatically.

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

Zero private variant bytes means that a second 40 GB of physical consumption cannot be inferred. Keep the existing 40 GB content cap (25 GB on zakalwe). Private bytes exclude shared extents from **all** members of a clone family; summing private bytes does not recover that family's physical total. Allocated bytes can count the shared extents again. Use `df` and `diskutil apfs list` for volume/container capacity. These were live, sequential scans, not an atomic or drained snapshot; three files vanished during arbitrary's scan, reported explicitly.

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

The current snapshot does not reproduce rascal's earlier full-disk event, and there is no historical clone-aware inventory identifying which path grew then. Do not claim that variants, a work-directory leak or ignored environment substitution caused it. What is established is shared-container competition from build output, caches and system/tooling volumes, plus missing disk-headroom alerting. Keep all 10/12 slots and current content caps. Work reserves are 2 GB per slot, with 4 GB temporary writes and separate free headroom. The baseline shortfalls are 22.5 GB on arbitrary, 17.5 GB on determinist, 14.0 GB on rascal and 67.9 GB on zakalwe. The concrete relocation plan below closes them without assuming CAS eviction frees clone-shared blocks.

The existing [CI cache budget](../../.buildkite/steps/disk-cache-gc-cap.sh) limits disk-cache idle GC to 11G (11.81 decimal GB) on small containers and 46G (49.39 GB) on large containers. Its historical 13 GB incident reserve is superseded by the whole-container target of max(40 GB, 15%). The cache caps stay unchanged. The repository archive cache has no size GC. Read the actual paths from `.ci.bazelrc` (`build:ci-darwin --disk_cache` and `--repository_cache`); on rascal the shared `/Volumes/ssd` allocation is 17.1 GB, including both, inside the baseline. Keep at least 15% of its 40 GB quota free (6 GB); allow up to 11.81 GB disk cache and 22.19 GB repository cache there. If the latter exceeds that planning allowance, relocate the repository cache to the external container and update that host's CI configuration before resuming. Do not increase the quota or cache caps to conceal pressure.

## Close the shortfalls

The owner supplies a separate external APFS disk on each small Mac, with at least 200 GB capacity and 150 GB available before migration. On arbitrary, determinist and rascal that disk is mounted at `/Volumes/build-storage`. Zakalwe has no `/Volumes/build-storage`; its external 2 TB disk is already mounted at `/Volumes/ssd` (APFS, case-insensitive, Owners Enabled; volume root `root:wheel 775`). `/Volumes/ssd/bazel/` is owned by `brianduff` and already holds the CI `repo_cache` and `disk_cache`. A sibling volume in the internal APFS container is insufficient: verify distinct container identifiers with `diskutil apfs list`. This is a physical storage requirement for the three `/Volumes/build-storage` hosts, not a claim that those disks are already attached. The large Macs need no reclamation under the corrected 75 GB headroom target (80.7/48.3 GB margins).

| Host        | Consumer relocated from internal disk          | Expected private GB freed | Other reclamation                                              | Expected internal margin after reserves |
| ----------- | ---------------------------------------------- | ------------------------- | -------------------------------------------------------------- | --------------------------------------- |
| arbitrary   | `/private/var/tmp/bazel_darwin_ci_output_base` | 24.74                     | none                                                           | 2.24 GB                                 |
| determinist | same CI output-base root                       | 20.20                     | none                                                           | 2.70 GB                                 |
| rascal      | same CI output-base root                       | 24.16                     | none; retain the measured 17.1 GB cache volume                 | 10.16 GB                                |
| zakalwe     | same root plus `~/Library/Caches`              | 21.93 + 31.32             | remove the measured simulator runtime image, expected 18.08 GB | 3.43 GB                                 |

These are projections from recorded private bytes, not observed cleanup results. The simulator image's allocated size may include shared blocks; credit only the actual container free-space increase. Migration removes each original only after verification, so rollback copies must not remain on the internal disk. Output-base and cache regrowth then occurs externally. Budget the external container for 60 GB output bases, 60 GB Library caches (zakalwe), 40 GB free headroom and 40 GB margin; on other hosts the Library allowance is spare. Inspect these sizes and both disks after a normal four-job build burst, with unchanged concurrency. If a projection falls short, keep jobs paused and move the repository cache to the same external container within its spare allowance, measuring the result; never resume on the strength of this arithmetic alone.

Read-only identification, after draining all Buildkite jobs and actions and shutting down their Bazel servers using each job's normal Bazel startup flags:

```sh
REPO=/absolute/path/to/mono/tools/remote-execution
diskutil apfs list
df -k /System/Volumes/Data /Volumes/ssd /Volumes/build-storage
/usr/bin/python3 "$REPO/nativelink/worker_disk_usage.py" /private/var/tmp/bazel_darwin_ci_output_base "$HOME/Library/Caches" /Volumes/ssd
du -sk /private/var/tmp/bazel_darwin_ci_output_base/* "$HOME/Library/Caches"/* /Volumes/ssd/*
xcrun simctl runtime list
mount | rg CoreSimulator
```

On zakalwe omit `/Volumes/build-storage` from `df` (that mount does not exist); `/Volumes/ssd` is the external disk.

On zakalwe, use the runtime list and mount output to identify the 18.08 GB simulator runtime, not a device's data directory. Remove that runtime with `xcrun simctl runtime delete <runtime-UUID-from-list>`; Xcode can download it again if needed. This host's disk plan moves its cache/output allocation externally before reinstalling runtimes, and the final free-space check still applies. Do not delete mounted simulator files directly.

For the output-base root on each small Mac, the exact owner-run migration is below. Run it as `brianduff` (the user that Mac CI Buildkite LaunchAgents and Bazel run as, primary group `staff`) only while its Bazel servers and jobs are stopped; copying a live output base is invalid. `ditto` preserves metadata. The recursive diff must succeed before removal; confirm the source and destination paths on screen. No worker executes these commands automatically.

The resolved symlink target must be case-insensitive APFS: `diskutil info <volume> | grep 'Personality:'` must read plain `APFS`, not `Case-sensitive APFS`. macOS bundle loading assumes case-insensitive path lookups; a case-sensitive target fails `mac-app-build` the same way a former case-sensitive `/Volumes/ssd` did. Before pasting either block, drain the host and pause new Buildkite jobs and NativeLink actions. Keep them paused through migration and the capacity gate. Run the block in a shell as `brianduff` from the root of a `mono` checkout, setting `MONO_ROOT` to that checkout's absolute path. Each block finds every recorded CI server under the output root and selects its output base explicitly, including servers belonging to other Buildkite checkouts. It checks that each recorded process has exited before copying; a live PID aborts the block. Do not run other Bazel commands against this output root during migration.

On arbitrary, determinist and rascal:

```sh
set -eu
test -d /Volumes/build-storage
diskutil info /Volumes/build-storage | grep -Eq 'File System Personality: +APFS$'
MONO_ROOT=/absolute/path/to/mono
test -f "$MONO_ROOT/.ci.darwin.startup.bazelrc"
servers=$(mktemp)
find -H /private/var/tmp/bazel_darwin_ci_output_base -type f -path '*/server/server.pid.txt' -print > "$servers"
while IFS= read -r pidfile; do
  server_pid=$(cat "$pidfile")
  case "$server_pid" in ''|*[!0-9]*) echo "Invalid server PID: $pidfile" >&2; exit 1;; esac
  output_base=${pidfile%/server/server.pid.txt}
  bazel --bazelrc="$MONO_ROOT/.ci.darwin.startup.bazelrc" --output_base="$output_base" shutdown
  if kill -0 "$server_pid" 2>/dev/null; then
    echo "Bazel server $server_pid still running in $output_base; stop migration" >&2
    exit 1
  fi
done < "$servers"
rm "$servers"
test ! -e /Volumes/build-storage/ci-output-bases
sudo mkdir -p /Volumes/build-storage/ci-output-bases
sudo chown brianduff:staff /Volumes/build-storage/ci-output-bases
ditto /private/var/tmp/bazel_darwin_ci_output_base /Volumes/build-storage/ci-output-bases
diff -qr /private/var/tmp/bazel_darwin_ci_output_base /Volumes/build-storage/ci-output-bases
sudo rm -rf /private/var/tmp/bazel_darwin_ci_output_base
ln -s /Volumes/build-storage/ci-output-bases /private/var/tmp/bazel_darwin_ci_output_base
chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
```

On zakalwe the target is `/Volumes/ssd/bazel/ci-output-bases`. The parent `/Volumes/ssd/bazel/` is already owned by `brianduff`, so create the directory with plain `mkdir` and no sudo:

```sh
set -eu
test -d /Volumes/ssd/bazel
diskutil info /Volumes/ssd | grep -Eq 'File System Personality: +APFS$'
MONO_ROOT=/absolute/path/to/mono
test -f "$MONO_ROOT/.ci.darwin.startup.bazelrc"
servers=$(mktemp)
find -H /private/var/tmp/bazel_darwin_ci_output_base -type f -path '*/server/server.pid.txt' -print > "$servers"
while IFS= read -r pidfile; do
  server_pid=$(cat "$pidfile")
  case "$server_pid" in ''|*[!0-9]*) echo "Invalid server PID: $pidfile" >&2; exit 1;; esac
  output_base=${pidfile%/server/server.pid.txt}
  bazel --bazelrc="$MONO_ROOT/.ci.darwin.startup.bazelrc" --output_base="$output_base" shutdown
  if kill -0 "$server_pid" 2>/dev/null; then
    echo "Bazel server $server_pid still running in $output_base; stop migration" >&2
    exit 1
  fi
done < "$servers"
rm "$servers"
test ! -e /Volumes/ssd/bazel/ci-output-bases
mkdir /Volumes/ssd/bazel/ci-output-bases
ditto /private/var/tmp/bazel_darwin_ci_output_base /Volumes/ssd/bazel/ci-output-bases
diff -qr /private/var/tmp/bazel_darwin_ci_output_base /Volumes/ssd/bazel/ci-output-bases
sudo rm -rf /private/var/tmp/bazel_darwin_ci_output_base
ln -s /Volumes/ssd/bazel/ci-output-bases /private/var/tmp/bazel_darwin_ci_output_base
chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
```

`sudo rm -rf` is kept on the removal line because Bazel output bases contain read-only directories that an unprivileged `rm -rf` cannot unlink. Create the symlink as `brianduff` with no `sudo` (`/private/var/tmp` is world-writable with the sticky bit), then run `chown -h brianduff:staff` so the symlink's group is `staff` rather than `wheel` inherited from `/private/var/tmp` (`-h` updates the symlink itself rather than following it to the target; prefix with `sudo` if the symlink was created as `root`).

Verify ownership on both the symlink and the SSD target directory, and run a Bazel command as `brianduff` from a `mono` checkout that writes to the output base. Substitute `/Volumes/ssd/bazel/ci-output-bases` for the `stat` path on zakalwe:

```sh
ls -ld /private/var/tmp/bazel_darwin_ci_output_base
stat -f '%Su:%Sg %N' /Volumes/build-storage/ci-output-bases
bazel --bazelrc=.ci.darwin.startup.bazelrc info output_base
```

Both `ls -ld` and `stat` must show `brianduff` / `staff`, and `bazel info output_base` must succeed.

**Troubleshooting:** If Bazel fails with `mkdir … (error: 13)` (`EACCES`), ownership on `/private/var/tmp/bazel_darwin_ci_output_base` or the SSD target directory is wrong (for example `root:wheel` from `sudo ln -s` or `sudo mkdir`). Fix it with `sudo chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base` and `sudo chown -R brianduff:staff` on `/Volumes/build-storage/ci-output-bases` or `/Volumes/ssd/bazel/ci-output-bases`.

On zakalwe, also log out other applications using the user's caches and migrate that root while the user session is quiescent. Use `/Volumes/ssd/bazel/Library-Caches` under the `brianduff`-owned parent; the volume root is not writable by `brianduff`. Run as `brianduff`:

```sh
set -eu
test -d /Volumes/ssd/bazel
test -w /Volumes/ssd/bazel
test ! -e /Volumes/ssd/bazel/Library-Caches
ditto "$HOME/Library/Caches" /Volumes/ssd/bazel/Library-Caches
diff -qr "$HOME/Library/Caches" /Volumes/ssd/bazel/Library-Caches
rm -rf "$HOME/Library/Caches"
ln -s /Volumes/ssd/bazel/Library-Caches "$HOME/Library/Caches"
```

Mount the external disk before starting jobs. On arbitrary, determinist and rascal verify `test -d /Volumes/build-storage/ci-output-bases`; on zakalwe verify `test -d /Volumes/ssd/bazel/ci-output-bases`. On every host verify `readlink /private/var/tmp/bazel_darwin_ci_output_base`. A disconnected disk must stop builds, not redirect writes internally. To roll back, drain again, replace the symlink with a `ditto` copy from external storage only after verifying enough internal capacity, then repeat the capacity gate. Do not remove the external copy until rollback verification succeeds.

Acceptance: after migration and again after a normal build burst, `df -k /System/Volumes/Data` must show at least 64,000,000,000 bytes available on arbitrary/determinist/rascal or 68,000,000,000 on zakalwe (40 GB free + 4 GB temp + 2 GB per slot). Multiply `Available` KiB by 1024. Check with `diskutil apfs list` that the container agrees. Large hosts need 103 GB (75 + 4 + 24). Also verify external free space is at least 40 GB and `/Volumes/ssd` at least 15% free. Repeat inventory after sustained builds; these are capacity gates, not filesystem quotas. Keep the host paused if any gate fails. No space savings or production acceptance has been observed during this revision.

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

The inspected live plists already have the intended caps and slots: 40 GB content on five Macs, 25 GB on zakalwe; 12 slots on anaplian/skaffen/zakalwe, 10 on arbitrary/determinist/rascal. No worker config installation or restart is required for these changes. Complete the owner-run capacity plan above before resuming a full host.

For a new installation, fill the template's path/name/address placeholders and set `NL_WORKER_SLOTS` by hand from the host table. The renderer only enforces the content cap; it preserves lower existing limits and every other setting. Review its staged output before installation:

```sh
PLIST="$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
STAGE=$(mktemp -d "$HOME/nativelink-budget.XXXXXX")
/usr/bin/python3 "$REPO/nativelink/worker_disk_budget.py" --plist "$PLIST" > "$STAGE/worker.plist"
plutil -lint "$STAGE/worker.plist"
diff -u "$PLIST" "$STAGE/worker.plist"
```

Expect only a content-cap reduction if needed; a configured live host produces no change. Unknown hosts are rejected until reviewed. Follow the README cutover procedure for an actual new installation.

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

The preview uses Grafana's evaluator without saving rules or sending notifications: healthy space, both threshold boundaries, low absolute space, low percentage, a healthy 40 GB quota with 23 GB available, quota exhaustion, zero space, failed scrape and missing filesystem metrics. Confirm the two disk rules appear after reload, and inspect each host/mount in Grafana. A warning on an already-full disk is expected; resolve the disk pressure, not the threshold. Missing metrics must alert rather than treating a healthy latency probe as proof of free space.

The absolute 40 GB threshold applies only above 40 GB volume capacity; all watched volumes retain the 15% threshold. Data volumes keep both thresholds. Quota reporting is covered by fixtures, not a new live host observation.
