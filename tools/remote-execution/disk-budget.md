# Mac worker disk budget: evidence and rollout

The [host budget table](README.md#disk-budgets-to-install) accounts for the indexed CAS, executable variants, concurrent work, Buildkite output bases and the rest of the host. Content caps remain 40 GB on seven Macs and 25 GB on `zakalwe`. Inventory slots are 28 on `gravitas`/`killingtime`, 12 on `anaplian`/`skaffen`/`zakalwe`/`determinist`, and 10 on `rascal` and `arbitrary`. On `arbitrary`, `determinist`, and `rascal`, `hosts.json` now places `NL_WORKER_DATA` (`store` and `work`) on each host's 2.0 TB external APFS SSD at `/Volumes/build-storage/nativelink/v1.8` (staged `arbitrary` first via `canary_hosts`), and `.buildkite/steps/ci-env.sh` places `mono`'s `repobin` cache at `/Volumes/build-storage/repobin-cache`. Removing the old internal `/Users/brianduff/nativelink/v1.8` directory after soak remains owner-run; no live deletion is automated.

## 2026-12-29 relocation of NativeLink worker data to `/Volumes/build-storage`

### Why worker data stayed on the internal disk in early December, and what remains unproven

1. **Historical reason worker data was kept internal:**
   - During the November 2026 NativeLink 1.8.6 cutover (`mono#3745`), `arbitrary`, `determinist`, and `rascal` had no `/Volumes/build-storage` drives and used `/Users/brianduff/nativelink/v1.8`. `zakalwe` initially placed `NL_WORKER_DATA` on external `/Volumes/ssd/nativelink/v1.8` using an **ad-hoc signed** `nativelink` binary (`cdhash`-only identity). Unanswered macOS removable-volume TCC prompts blocked filesystem syscalls in the kernel while SSH stayed responsive, and every worker rebuild changed the `cdhash`, invalidating TCC grants; `zakalwe` was evacuated to internal `~/nativelink-data/v1.8` and `com.brianduff.nativelink-volume` (`mono#4010`, 2026-12-01) was deployed to detect stalls and stop Buildkite agents.
   - When the initial disk-budget reclamation (`mono#4370`, 2026-12-07) was designed, Developer ID worker signing (`mono#4383`, `mono#4408`, `mono#4415`, `mono#4418`, 2026-12-07..08) had not yet rolled out across the fleet. Because clone-aware measurement showed `store/content.exec` had zero private bytes on APFS, moving only `/private/var/tmp/bazel_darwin_ci_output_base` (20.2–24.7 GB private) to `/Volumes/build-storage` appeared nearly sufficient (+2.24 GB margin on `arbitrary`, -1.30 GB on `determinist`, +10.16 GB on `rascal`) without putting worker data back on an external volume before signed-identity TCC behavior was established.
   - By 2026-12-29 ~01:30 CST, growth in other internal consumers erased those thin margins: internal container free space dropped to **23.0 GB** on `arbitrary` (falling to **0.12 GB** at 00:40 CST with all slots busy, 12 GB in `work`, and 18 `"No space left"` worker log errors), **38.4 GB** on `determinist` (7-day low **12.4 GB**), and **61.6 GB** on `rascal` (7-day low **13.4 GB**), while `/Volumes/build-storage` sat at **1.92–1.94 TB free of 2.0 TB**.
2. **Confirmed in code and live read-only inspection (2026-12-29):**
   - `arbitrary`, `determinist`, and `rascal` all run the Developer ID-signed worker at `/Users/brianduff/nativelink/nativelink` (`Identifier=com.brianduff.nativelink`, `TeamIdentifier=6ZYE3S7J62`, stable designated requirement without version or cdhash, embedded `macos-worker-info.plist`, distinct Mach-O `LC_UUID`, `"signed_baseline": true`).
   - `com.brianduff.nativelink.plist` launches `/Users/brianduff/nativelink/nativelink` directly (no shell wrapper) with `WorkingDirectory` on the internal disk, and `action-env.sh` ends with `exec "$@"` without spawning separate launchd services, so macOS attributes child action tools to `nativelink`.
   - `/Volumes/build-storage` on all three hosts is a mounted 2.0 TB (`2,000,189,177,856` B) **case-insensitive APFS** external PCIe SSD (`Owners: Disabled`, writable `0775` `brianduff:staff`). Keeping both `store` and `work` under `/Volumes/build-storage/nativelink/v1.8` preserves same-volume APFS `clonefile(2)` for `store/content.exec` and staged action executables.
3. **What remains unproven until the staged owner rollout:**
   - **Full Disk Access is not yet granted to `nativelink` on the three M6 minis:** read-only inspection of `/Library/Application Support/com.apple.TCC/TCC.db` on 2026-12-29 confirmed `/Users/brianduff/nativelink/nativelink` holds `kTCCServiceDeveloperTool` (`auth_value=2`) on `arbitrary`, `determinist`, and `rascal`, and `buildkite-agent` holds `kTCCServiceSystemPolicyAllFiles`, **but `nativelink` has no `kTCCServiceSystemPolicyAllFiles` (Full Disk Access) or removable-volume grant yet**. The owner must grant Full Disk Access to `/Users/brianduff/nativelink/nativelink` on each Mac before unblocking its deploy gate (`runbooks/ci-worker-runbook.md` N12).
   - **Subprocess TCC attribution and upgrade survival on macOS 27.2.1:** source inspection cannot prove every Xcode/toolchain helper or XPC service inherits `nativelink`'s Full Disk Access without a one-time prompt on `/Volumes/build-storage`, or that the removable-volume/FDA grant survives the next binary replacement under load. `com.brianduff.nativelink-volume` (automatically updated by `install.py` to probe `/Volumes/build-storage` and `/Volumes/build-storage/nativelink/v1.8`) remains the fail-closed safety net.
   - **External drive throughput under combined CI + worker load:** sustained read/write/metadata speed of `/Volumes/build-storage` is unmeasured before the pre-switch speed check in N12, which is why `arbitrary` rolls out and soaks alone before `determinist` and `rascal` are unblocked.

### What `/Volumes/ssd` is on each Mac worker

`/Volumes/ssd` is **not** uniform across the Mac fleet:

| Hosts                                | Hardware & internal container | What `/Volumes/ssd` actually is                                                   | Separate external `/Volumes/build-storage` |
| ------------------------------------ | ----------------------------- | --------------------------------------------------------------------------------- | ------------------------------------------ |
| `arbitrary`, `determinist`, `rascal` | Mac18,5 M6 mini, `245.1 GB`   | **Internal** APFS sibling volume (`disk3s7`, `40 GB` quota, ~`25.5 GB` used)      | **Yes:** `2.0 TB` external PCIe APFS SSD   |
| `gravitas`, `killingtime`            | Mac17,14 Studio, `994.6 GB`   | **Internal** APFS sibling volume (`disk3s8`, `250 GB` quota live, ~`112 GB` used) | None (ample internal container headroom)   |
| `anaplian`, `skaffen`                | Mac16,10 M4 mini, `494.4 GB`  | **External** `4.0 TB` USB APFS SSD (`disk5s1` / `disk4s1`)                        | None (`/Volumes/ssd` is external)          |
| `zakalwe`                            | Mac16,10 M4 mini, `245.1 GB`  | **External** `2.0 TB` PCIe APFS SSD (`disk5s1`, holds CI caches + output bases)   | None (`/Volumes/ssd` is external)          |

Moving `NL_WORKER_DATA` to `/Volumes/ssd` on `arbitrary`, `determinist`, or `rascal` would keep every byte inside the same 245.1 GB internal APFS container `disk3` (and hit its 40 GB quota). `install.py` therefore compares `APFSContainerReference` of any `/Volumes/<name>` worker data volume against `/System/Volumes/Data` and refuses volumes that share the internal APFS container.

### Other internal disk consumers on `arbitrary`, `determinist`, and `rascal` (measured 2026-12-29)

Read-only `du -sk` measurements (`1 KiB = 1024 B`, decimal GB) of non-NativeLink internal consumers across the three 245.1 GB M6 minis:

| Internal path                                         | `arbitrary` | `determinist` | `rascal` | Cause and disposition                                                                                                                                                                                                                                                                                                                                                                                             |
| ----------------------------------------------------- | ----------- | ------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/Volumes/ssd/bazel/repo_cache`                       | 13.21 GB    | 13.53 GB      | 13.73 GB | Shared `.ci.bazelrc` `--repository_cache` inside the 40 GB internal quota volume; Bazel 9.3.3 has no size-based repo-cache GC. Left in place (~14 GB quota headroom remains).                                                                                                                                                                                                                                     |
| `/Volumes/ssd/bazel/disk_cache`                       | 11.84 GB    | 12.01 GB      | 12.06 GB | Shared `.ci.bazelrc` `--disk_cache` inside the 40 GB internal quota volume; already capped at `11G` (`11.81 GB`) by `.buildkite/steps/disk-cache-gc-cap.sh`.                                                                                                                                                                                                                                                      |
| `~/Library/Caches/bazel`                              | 22.28 GB    | 16.67 GB      | 14.79 GB | Default Bazel output bases from **other** Buildkite pipelines sharing these Macs (`flunge*`, `appoint*`, `isse-ci`) that do not pass `mono`'s `.ci.darwin.startup.bazelrc`. Out of scope for `mono`; can be moved by setting `--output_user_root` in those repos or symlinking `~/Library/Caches/bazel` to `/Volumes/build-storage`.                                                                              |
| `/Applications` (Xcode 27.2 + 26.5, tools)            | ~13.0 GB    | ~13.0 GB      | ~13.0 GB | Required local Xcode toolchains; keep internal.                                                                                                                                                                                                                                                                                                                                                                   |
| `~/.cache/repobin`                                    | 10.46 GB    | 8.76 GB       | 11.30 GB | `repobin` built-tool cache (`binaries/` 8.64–8.74 GB at up to 32 entries/tool, plus `bazel-output-base/` 0–1.32 GB). **Moved in this PR** for `mono` CI jobs: `.buildkite/steps/ci-env.sh` (`ci_repobin_cache_configure`) exports `REPOBIN_CACHE_DIR=/Volumes/build-storage/repobin-cache` whenever `/Volumes/build-storage` is a mounted writable volume. Old `~/.cache/repobin` can be deleted once idle (N12). |
| `~/.cache/bazelcache`                                 | 1.08 GB     | 0.22 GB       | 1.02 GB  | Non-CI `.bazelrc` fallback disk cache from ad-hoc commands; small, leave alone.                                                                                                                                                                                                                                                                                                                                   |
| `~/.cache/flunge` + `~/.cache/flunge-ci-node`         | 0.84 GB     | 0.84 GB       | 0.84 GB  | Non-`mono` pipeline caches; leave alone.                                                                                                                                                                                                                                                                                                                                                                          |
| `~/Library/Caches/{checkleft,bazelisk,Homebrew}`      | 0.99 GB     | 0.98 GB       | 0.99 GB  | Small tool download caches (~0.31–0.37 GB each); leave alone.                                                                                                                                                                                                                                                                                                                                                     |
| `~/.cache/{zig,nativelink-release,nativelink-verify}` | 0.44 GB     | 0.47 GB       | 0.47 GB  | Zig cache (0.21–0.28 GB) and bounded NativeLink build/verify source checkouts (0.19–0.23 GB); leave alone.                                                                                                                                                                                                                                                                                                        |
| `~/nativelink/nativelink-1.*`                         | 0.17 GB     | 0.17 GB       | 0.17 GB  | Pre-release-pipeline standalone worker binaries from November 2026; optional manual cleanup while worker is active on `~/nativelink/nativelink`.                                                                                                                                                                                                                                                                  |

### Updated capacity budget on `arbitrary`, `determinist`, and `rascal` (including 12 slots)

| Host          | Slots (current / target)  | Idle internal free (2026-12-29 before move) | Physical internal bytes reclaimed (`~/nativelink/v1.8` + `~/.cache/repobin`) | Expected internal free (idle **and** all 12 slots busy) | External `/Volumes/build-storage` worker budget (`40 GB` store + `4 GB` tmp + `24 GB` work at 12 slots) | Expected external free (of `2.0 TB`) |
| ------------- | ------------------------- | ------------------------------------------- | ---------------------------------------------------------------------------- | ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------ |
| `arbitrary`   | 10 (12-slot budget check) | 23.0 GB                                     | ~40 GB store (+ 10.5 GB `repobin`)                                           | **~63.0 GB** (**~73.5 GB** after `repobin` cleanup)     | 68.0 GB                                                                                                 | ~1.85 TB                             |
| `determinist` | 12                        | 38.4 GB                                     | ~40 GB store (+ 8.8 GB `repobin`)                                            | **~78.4 GB** (**~87.2 GB** after `repobin` cleanup)     | 68.0 GB                                                                                                 | ~1.87 TB                             |
| `rascal`      | 10                        | 61.6 GB                                     | ~40 GB store (+ 11.3 GB `repobin`)                                           | **~101.6 GB** (**~112.9 GB** after `repobin` cleanup)   | 64.0 GB (10 slots) / 68.0 GB (12 slots)                                                                 | ~1.86 TB                             |

Because all worker `store/tmp` and `work` writes move to `/Volumes/build-storage/nativelink/v1.8`, running 12 concurrent actions on `arbitrary` and `determinist` consumes **0 GB** of additional internal container space, keeping `/System/Volumes/Data` well above the 40 GB free-space floor even under a full 12-slot burst. Follow [`runbooks/ci-worker-runbook.md` N12](runbooks/ci-worker-runbook.md) for the exact owner pre-checks, staged rollout (`arbitrary` first), post-switch verification, rollback, and old-directory deletion commands.

## Historical baseline (2026-12-06): APFS measurement and initial output-base relocation

A plain `du -sk` (39,229,324 KiB content and 38,926,520 KiB content.exec on rascal, 2026-12-06) is **not** evidence of 80 GB physical use. The pinned NativeLink [filesystem source](https://github.com/TraceMachina/nativelink/blob/37f3b206a8e6d55613abae2b18a0665fff24e096/nativelink-store/src/filesystem_store.rs) uses `std::fs::copy` in `create_executable_variant`. On macOS this first attempts an APFS clone. The variant remains read-only, so chmod, fsync and rename do not create another full set of data blocks. The executable-remover comment bounds file sizes, not physical APFS allocation. The local clonefile patch also shares executable inputs staged into action directories.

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

The current snapshot does not reproduce rascal's earlier full-disk event, and there is no historical clone-aware inventory identifying which path grew then. Do not claim that variants, a work-directory leak or ignored environment substitution caused it. What is established is shared-container competition from build output, caches and system/tooling volumes, plus missing disk-headroom alerting. Keep 12 slots on anaplian/skaffen/zakalwe/determinist, 10 on rascal and arbitrary, and the current content caps. Work reserves are 2 GB per slot, with 4 GB temporary writes and separate free headroom. The baseline shortfalls are 22.5 GB on arbitrary, 21.5 GB on determinist, 14.0 GB on rascal and 67.9 GB on zakalwe. Two extra slots on determinist add 4 GB of work reserve and widen that shortfall by 4 GB; the store cap is unchanged. The concrete relocation plan below does not assume CAS eviction frees clone-shared blocks. After the planned output-base move, arbitrary has a 2.24 GB margin and determinist still misses the planning target by 1.30 GB.

The existing [CI cache budget](../../.buildkite/steps/disk-cache-gc-cap.sh) limits disk-cache idle GC to 11G (11.81 decimal GB) on small containers and 46G (49.39 GB) on large containers. Its historical 13 GB incident reserve is superseded by the whole-container target of max(40 GB, 15%). The cache caps stay unchanged. The repository archive cache has no size GC. Read the actual paths from `.ci.bazelrc` (`build:ci-darwin --disk_cache` and `--repository_cache`); on rascal the shared `/Volumes/ssd` allocation is 17.1 GB, including both, inside the baseline. Keep at least 15% of its 40 GB quota free (6 GB); allow up to 11.81 GB disk cache and 22.19 GB repository cache there. If the latter exceeds that planning allowance, relocate the repository cache to the external container and update that host's CI configuration before resuming. Do not increase the quota or cache caps to conceal pressure.

## Close the shortfalls

The owner supplies a separate external **case-insensitive** APFS disk on each small Mac, with at least 200 GB capacity and 150 GB available before migration. On arbitrary, determinist and rascal that disk is mounted at `/Volumes/build-storage` (format with `diskutil eraseDisk APFS build-storage /dev/diskN` — `APFS`, not case-sensitive `APFSX`). Zakalwe has no `/Volumes/build-storage`; its external 2 TB disk is already mounted at `/Volumes/ssd` (APFS, case-insensitive, Owners Enabled; volume root `root:wheel 775`). `/Volumes/ssd/bazel/` is owned by `brianduff` and already holds the CI `repo_cache` and `disk_cache`. A sibling volume in the internal APFS container is insufficient: verify distinct container identifiers with `diskutil apfs list`. This is a physical storage requirement for the three `/Volumes/build-storage` hosts, not a claim that those disks are already attached. The large Macs need no reclamation under the 75 GB headroom target (80.7/48.3 GB margins).

The Darwin CI output base must stay on case-insensitive APFS that remains mounted (see `.ci.darwin.startup.bazelrc`). Pointing it at case-sensitive `/Volumes/ssd` broke `mac-app-build` xctest bundle loading under Xcode 26.5 on both CI Macs and was reverted. The same constraint applies to zakalwe's `~/Library/Caches` symlink: macOS apps assume case-insensitive paths. The migration scripts below abort if the target volume is case-sensitive.

| Host        | Consumer relocated from internal disk          | Expected private GB freed | Other reclamation                                              | Expected internal margin after reserves |
| ----------- | ---------------------------------------------- | ------------------------- | -------------------------------------------------------------- | --------------------------------------- |
| arbitrary   | `/private/var/tmp/bazel_darwin_ci_output_base` | 24.74                     | none                                                           | 2.24 GB                                 |
| determinist | same CI output-base root                       | 20.20                     | none                                                           | -1.30 GB                                |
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

For the output-base root on each small Mac, the exact owner-run migration is below. Paste each block into bash as `brianduff` (the user that Mac CI Buildkite LaunchAgents and Bazel run as, primary group `staff`) only while its Bazel servers and jobs are stopped; copying a live output base is invalid. Interactive zsh does not treat `#` as a comment by default, so with `set -e` a paste would stop after `ditto` when it tries to run the following `#` line as a command. `ditto` preserves metadata that the unprivileged user can set; files under `/private/var/tmp` inherit group `wheel`, which `brianduff` cannot assign, so the copy is `brianduff:staff`. The rsync dry-run compares without owner or group (`-rlptD`, not `-a`) and must itemize no differences before removal (`-i`; `-O` drops directory-mtime-only lines). Without `-i`, openrsync (`/usr/bin/rsync`) prints nothing and still exits 0 when files are missing, extra, or different. Confirm the source and destination paths on screen. No worker executes these commands automatically.

The resolved symlink target must be case-insensitive APFS: `diskutil info <volume> | grep 'Personality:'` must read plain `APFS`, not `Case-sensitive APFS`. macOS bundle loading assumes case-insensitive path lookups; a case-sensitive target fails `mac-app-build` the same way a former case-sensitive `/Volumes/ssd` did. Before pasting either block, drain the host and pause new Buildkite jobs and NativeLink actions. Keep them paused through migration and the capacity gate. Run the block under bash as `brianduff` from the root of a `mono` checkout, setting `MONO_ROOT` to that checkout's absolute path. Each block finds every recorded CI server under the output root and selects its output base explicitly, including servers belonging to other Buildkite checkouts. It checks that each recorded process has exited before copying; a live PID aborts the block. Do not run other Bazel commands against this output root during migration.

On arbitrary, determinist and rascal:

```sh
bash <<'EOF'
set -eu
test -d /Volumes/build-storage
info=$(diskutil info /Volumes/build-storage)
if echo "$info" | grep -qiE 'Case-sensitive APFS|File System Personality:[[:space:]]+APFSX'; then
  echo "error: /Volumes/build-storage is case-sensitive; format with diskutil eraseDisk APFS (not APFSX). A case-sensitive output base breaks mac-app-build xctest bundle loading." >&2
  exit 1
fi
if ! echo "$info" | grep -qE 'File System Personality:[[:space:]]+APFS[[:space:]]*$'; then
  echo "error: /Volumes/build-storage must be case-insensitive APFS" >&2
  echo "$info" | grep 'File System Personality' >&2
  exit 1
fi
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
# Do not use diff -qr: it follows dangling Bazel convenience symlinks and exits 2.
# -n dry-run, -c checksum, -i itemize (required: without it the dry-run is silent
# even on a mismatch), -O omit directory mtimes. Compare without -g/-o: unprivileged
# ditto cannot preserve group wheel inherited from /private/var/tmp, and the copy
# is meant to be brianduff:staff. set -e aborts on a nonzero rsync exit; nonempty
# itemized output also aborts before rm -rf.
copy_diff=$(rsync -rlptDnciO --delete /private/var/tmp/bazel_darwin_ci_output_base/ /Volumes/build-storage/ci-output-bases/)
if [[ -n "$copy_diff" ]]; then
  echo "$copy_diff" >&2
  echo "error: output-base copy differs from source" >&2
  exit 1
fi
sudo rm -rf /private/var/tmp/bazel_darwin_ci_output_base
ln -s /Volumes/build-storage/ci-output-bases /private/var/tmp/bazel_darwin_ci_output_base
chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
EOF
```

On zakalwe the target is `/Volumes/ssd/bazel/ci-output-bases`. The parent `/Volumes/ssd/bazel/` is already owned by `brianduff`, so create the directory with plain `mkdir` and no sudo:

```sh
bash <<'EOF'
set -eu
test -d /Volumes/ssd/bazel
info=$(diskutil info /Volumes/ssd)
if echo "$info" | grep -qiE 'Case-sensitive APFS|File System Personality:[[:space:]]+APFSX'; then
  echo "error: /Volumes/ssd is case-sensitive; format with diskutil eraseDisk APFS (not APFSX). A case-sensitive output base breaks mac-app-build xctest bundle loading." >&2
  exit 1
fi
if ! echo "$info" | grep -qE 'File System Personality:[[:space:]]+APFS[[:space:]]*$'; then
  echo "error: /Volumes/ssd must be case-insensitive APFS" >&2
  echo "$info" | grep 'File System Personality' >&2
  exit 1
fi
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
# Do not use diff -qr: it follows dangling Bazel convenience symlinks and exits 2.
# -n dry-run, -c checksum, -i itemize (required: without it the dry-run is silent
# even on a mismatch), -O omit directory mtimes. Compare without -g/-o: unprivileged
# ditto cannot preserve group wheel inherited from /private/var/tmp, and the copy
# is meant to be brianduff:staff. set -e aborts on a nonzero rsync exit; nonempty
# itemized output also aborts before rm -rf.
copy_diff=$(rsync -rlptDnciO --delete /private/var/tmp/bazel_darwin_ci_output_base/ /Volumes/ssd/bazel/ci-output-bases/)
if [[ -n "$copy_diff" ]]; then
  echo "$copy_diff" >&2
  echo "error: output-base copy differs from source" >&2
  exit 1
fi
sudo rm -rf /private/var/tmp/bazel_darwin_ci_output_base
ln -s /Volumes/ssd/bazel/ci-output-bases /private/var/tmp/bazel_darwin_ci_output_base
chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
EOF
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

On zakalwe, also log out other applications using the user's caches and migrate that root while the user session is quiescent. Use `/Volumes/ssd/bazel/Library-Caches` under the `brianduff`-owned parent; the volume root is not writable by `brianduff`. Grant Full Disk Access to this session first (System Settings → Privacy & Security → Full Disk Access: Terminal, or the SSH wrapper if migrating over SSH). Without it, `ditto` and `rm -rf` abort on TCC-protected `com.apple.*` entries. Run under bash as `brianduff`:

```sh
bash <<'EOF'
set -eu
test -d /Volumes/ssd/bazel
test -w /Volumes/ssd/bazel
info=$(diskutil info /Volumes/ssd)
if echo "$info" | grep -qiE 'Case-sensitive APFS|File System Personality:[[:space:]]+APFSX'; then
  echo "error: /Volumes/ssd is case-sensitive; format with diskutil eraseDisk APFS (not APFSX). macOS apps assume case-insensitive cache paths." >&2
  exit 1
fi
if ! echo "$info" | grep -qE 'File System Personality:[[:space:]]+APFS[[:space:]]*$'; then
  echo "error: /Volumes/ssd must be case-insensitive APFS" >&2
  echo "$info" | grep 'File System Personality' >&2
  exit 1
fi
# Probe a TCC-protected directory; Permission denied means Full Disk Access is missing.
ls "$HOME/Library/Caches"/com.apple.* >/dev/null
test ! -e /Volumes/ssd/bazel/Library-Caches
ditto "$HOME/Library/Caches" /Volumes/ssd/bazel/Library-Caches
# Same itemized dry-run as the output-base copy: -i is required, -O omits dir
# mtimes, and -rlptD omits owner/group.
copy_diff=$(rsync -rlptDnciO --delete "$HOME/Library/Caches/" /Volumes/ssd/bazel/Library-Caches/)
if [[ -n "$copy_diff" ]]; then
  echo "$copy_diff" >&2
  echo "error: Library/Caches copy differs from source" >&2
  exit 1
fi
rm -rf "$HOME/Library/Caches"
ln -s /Volumes/ssd/bazel/Library-Caches "$HOME/Library/Caches"
EOF
```

Mount the external disk before starting jobs. On arbitrary, determinist and rascal verify `test -d /Volumes/build-storage/ci-output-bases`; on zakalwe verify `test -d /Volumes/ssd/bazel/ci-output-bases`. On every host verify `readlink /private/var/tmp/bazel_darwin_ci_output_base`. A disconnected disk must stop builds, not redirect writes internally. To roll back, drain again, replace the symlink with a `ditto` copy from external storage only after verifying enough internal capacity, then repeat the capacity gate. Do not remove the external copy until rollback verification succeeds.

Acceptance: after migration and again after a normal build burst, `df -k /System/Volumes/Data` must show at least 64,000,000,000 bytes available on arbitrary/rascal, or 68,000,000,000 on determinist/zakalwe (40 GB free + 4 GB temp + 2 GB per slot). Multiply `Available` KiB by 1024. Check with `diskutil apfs list` that the container agrees. Large hosts need 103 GB (75 + 4 + 24). Also verify external free space is at least 40 GB and `/Volumes/ssd` at least 15% free. Repeat inventory after sustained builds; these are capacity gates, not filesystem quotas.

Before resuming Buildkite agents, run the `//tools/boss/app-macos/...` tests locally against the relocated output base. That is the check that failed when the output base sat on case-sensitive `/Volumes/ssd`. The xctest bundle-load failure appears only when a bundle is loaded from this host's output base, so the tests must run here: `mac-app-build.sh` sets `CI_REMOTE_EXECUTION_ALLOWED=1`, and an inherited `CI_BAZEL_REMOTE_EXECUTOR` would send them to remote workers. Source `ci-env.sh` as that step does so the disk-cache GC cap is sized for this host; a bare `bazel --config=ci-darwin` uses the fleet-wide 3T cap. Run the block under bash with `set -euo pipefail`, matching `mac-app-build.sh`. Without `pipefail`, `_ci_run_bazel` runs `bazel ... 2>&1 | tee` and returns the `tee` status, so `bazel_verify_only test` can report success when the tests fail. In zsh, `BASH_SOURCE` is unset, so `ci-env.sh` sources `./fetch-boss-tags.sh` and then `exit 1`, closing the shell. `--nocache_test_results` re-runs the tests and leaves the build, disk, and remote caches intact. The filesystem under the output base is host state that is not part of the test's cache key — the same reason `ci-env.sh` does not answer its Linux sandbox drift check from the action cache. From a checkout whose Darwin CI startup rc points at `/private/var/tmp/bazel_darwin_ci_output_base` (now the symlink):

```sh
bash -c 'set -euo pipefail
unset CI_BAZEL_REMOTE_EXECUTOR
CI_REMOTE_EXECUTION_ALLOWED=1
CI_BAZEL_VERIFY_ONLY=1
source .buildkite/steps/ci-env.sh
tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh
bazel_verify_only test --nocache_test_results --build_tests_only --test_output=errors \
  //tools/boss/app-macos/...'
```

Confirm the Bazel summary has no `(cached) PASSED` lines before resuming agents. Keep the host paused if any gate fails, including this local `app-macos` run. As of 2026-12-06 no reclamation has been performed; these gates have not yet been passed on any host.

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

The inspected live plists already have the intended content caps: 40 GB on five Macs, 25 GB on zakalwe. Inventory slots are 12 on anaplian/skaffen/zakalwe/determinist and 10 on rascal and arbitrary; the automatic worker rollout applies a `hosts.json` slot change. Complete the owner-run capacity plan above before resuming a full host.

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

The preview uses Grafana's evaluator without saving rules or sending notifications: healthy space, both threshold boundaries, low absolute space, low percentage, a healthy 40 GB quota with 23 GB available, a 40 GiB quota of the same shape, quota exhaustion, zero space, failed scrape and missing filesystem metrics. Confirm the two disk rules appear after reload, and inspect each host/mount in Grafana. A warning on an already-full disk is expected; resolve the disk pressure, not the threshold. Missing metrics must alert rather than treating a healthy latency probe as proof of free space.

The absolute 40 GB threshold applies to `/System/Volumes/Data` and `/Volumes/build-storage`, and only when reported size is above 100 GB — well clear of a 40 GB (40e9) or 40 GiB (42949672960) quota. All watched volumes retain the 15% threshold. `/Volumes/ssd` is percent-only, so a healthy quota with 23 GB available does not warn. Quota reporting is covered by fixtures, including a 40 GiB size, not a live host observation.
