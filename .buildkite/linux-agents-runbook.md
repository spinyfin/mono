# Linux CI agent host runbook

For standing up a **new** Linux agent from scratch, including on GCE, see [`gce-agent-runbook.md`](gce-agent-runbook.md). For interactive host onboarding across macOS, local Linux mini PCs, and Azure Spot Linux remote-execution workers, see [`../tools/remote-execution/runbooks/ci-worker-runbook.md`](../tools/remote-execution/runbooks/ci-worker-runbook.md) (`bazel run //tools/remote-execution/runbooks:serve`).

This runbook documents the configuration of the Linux hosts backing the `bazel-any` Buildkite queue, and the maintenance procedures for touching them safely. It exists because a 2026-07-27 incident (below) cost hours to diagnose purely because none of this was written down anywhere durable — it lived only in a person's head and in an incident thread.

Host facts here were verified against the live hosts (`ssh empiricist` / `ssh zoologist` / `ssh diziet` as the `bduff` user) and the live Buildkite agent registrations (`bk agent list`) on 2026-07-27, and the power/boot facts in "Power loss and unattended recovery" on 2026-09-02/2026-09-03, except where explicitly noted as unverified. There is **no passwordless sudo** on any of these hosts for the `bduff` account, so anything that requires root is called out explicitly in "Needs operator input" at the end rather than guessed.

## Host inventory

The Linux side of the `bazel-any` queue is three hosts running four agent registrations. Other Linux agents exist on other queues (`sma-ci-1`/`sma-ci-2` on `bazel-any-test`, `sma-release-1` on `linux-release`); they are out of scope here and their userns config has not been checked — they may have the same AppArmor exposure described below.

| Host         | Agent(s)                       | OS                            |
| ------------ | ------------------------------ | ----------------------------- |
| `empiricist` | `empiricist-1`, `empiricist-2` | Ubuntu 26.04 LTS (`resolute`) |
| `zoologist`  | `zoologist-1`                  | Ubuntu 26.04 LTS (`resolute`) |
| `diziet`     | `diziet-1`                     | Ubuntu 26.04 LTS (`resolute`) |

`empiricist` runs two agent registrations from a single `buildkite-agent start` process (one `/usr/bin/buildkite-agent start` process, two build directories — `/var/lib/buildkite-agent/builds/empiricist-1/` and `.../empiricist-2/`); `zoologist` and `diziet` each run one. All four register on `queue=bazel-any` and are visible via `bk agent list --output json`.

Per `.buildkite/README.md`, `bazel-any` is a **heterogeneous fleet**: these four Linux agents share the queue with macOS agents (`anaplian.localdomain-1-any`/`-2-any`, `skaffen.localdomain-1-any`/`-2-any`). A `bazel-build-test` or `checks` job lands on whichever agent is free — worker code cannot pin a job to a specific host.

**Consequence: host configuration must be identical across all Linux agents, or failures appear intermittent and read as flakiness.** A job that fails on `empiricist` and passes on `zoologist` looks like a flaky test until someone checks whether the two hosts are actually configured the same way. The [`arch=` tag typo](#known-inconsistency-buildkite-agent-tag-typo) and the [BIOS version drift](#known-inconsistency-bios-version-drift-diziet-vs-zoologist) below are exactly this trap.

## The unprivileged-user-namespace requirement

### Background

Bazel's `linux-sandbox` execution strategy needs to create an unprivileged user namespace plus a mount namespace for each sandboxed action. If the kernel refuses that syscall, Bazel's sandbox-support probe (run once, at server startup) fails silently and the `linux-sandbox` strategy is never registered — there is no warning at that point, only a downstream failure once a `TestRunner` (or similar) action actually needs the strategy.

### The 2026-07-27 incident (worked example)

Every `bazel test` on the Linux agents failed with:

```
ERROR: 'linux-sandbox' was requested for mnemonic TestRunner but no strategy with that
identifier was registered. Valid values are: [dynamic_worker, processwrapper-sandbox,
standalone, dynamic, remote, worker, sandboxed, local]
INFO: 0 processes.
ERROR: Build did NOT complete successfully
```

On-host inspection of `empiricist` found:

```
$ unshare -Urm true
unshare: write failed /proc/self/uid_map: Operation not permitted
exit=1

$ sysctl kernel.apparmor_restrict_unprivileged_userns
kernel.apparmor_restrict_unprivileged_userns = 1
```

Root cause: Ubuntu 23.10+ ships an AppArmor restriction (`kernel.apparmor_restrict_unprivileged_userns`) that blocks the `uid_map` write an unprivileged user namespace create requires. That blocks Bazel's sandbox-support probe, so `linux-sandbox` never registers, and Bazel fails closed.

### Diagnosing it

Run the probe **as the `buildkite-agent` user**, not as yourself and not under `sudo`:

```sh
sudo -u buildkite-agent unshare -Urm true && echo OK || echo FAIL
```

**The trap, stated prominently: running this probe under `sudo` (or as any account with `CAP_SYS_ADMIN`/root) succeeds regardless of the AppArmor restriction, because root can always create namespaces.** A `sudo unshare -Urm true` that reports `OK` proves nothing about whether the actual unprivileged `buildkite-agent` user can create a namespace, and following that false signal is what misled the original diagnosis of this incident. Always drop to the unprivileged agent user first (`sudo -u buildkite-agent ...`, not `sudo su -` then run it as root).

Then check the three relevant sysctls:

```sh
sysctl kernel.apparmor_restrict_unprivileged_userns \
       user.max_user_namespaces \
       kernel.unprivileged_userns_clone
```

- `kernel.apparmor_restrict_unprivileged_userns` — must be `0` for unprivileged user namespaces to work under AppArmor's restriction (Ubuntu 23.10+ default is `1`, which blocks it).
- `user.max_user_namespaces` — must be non-zero (a `0` here disables user namespaces globally regardless of the AppArmor sysctl).
- `kernel.unprivileged_userns_clone` — legacy/Debian-lineage gate for the same feature; must be `1` if present.

As of 2026-07-27 (post-fix), all three Linux hosts report:

```
kernel.apparmor_restrict_unprivileged_userns = 0
user.max_user_namespaces = <large, host-specific>
kernel.unprivileged_userns_clone = 1
```

### The remedy

```sh
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
```

...and persist it across reboots via a drop-in, since a bare `sysctl -w` reverts on reboot:

```sh
# /etc/sysctl.d/60-bazel-linux-sandbox.conf
kernel.apparmor_restrict_unprivileged_userns = 0
```

This file exists on all three hosts today (verified 2026-07-27), containing exactly that one line.

### The security tradeoff (state it honestly)

Setting `kernel.apparmor_restrict_unprivileged_userns=0` re-enables unprivileged user namespace creation host-wide, for every user on the box, not just `buildkite-agent`. Unprivileged user namespaces are a real local-privilege-escalation attack surface — several kernel CVEs over the years have specifically required an unprivileged user namespace as a prerequisite. This is a **modest, deliberately accepted** increase in attack surface, justified because:

- These are dedicated, single-purpose CI builders, not general-purpose shared hosts.
- The Bazel `linux-sandbox` strategy genuinely requires this to function — there is no way to keep the restriction on and still get sandboxed local execution.

If a host's threat model changes (e.g. it stops being a dedicated CI builder), this tradeoff needs to be re-evaluated.

## Bazel server restart after this — and the two output roots

Bazel probes sandbox-strategy support **once, at server startup**, and caches the result for the life of that server process. Flipping the sysctl does **not** fix an already-running Bazel daemon — it will keep reporting `linux-sandbox` unregistered until it is restarted. This is the step most likely to be missed: the sysctl fix looks complete (the probe now succeeds standalone) while the daemon that CI actually talks to is still the stale one.

The Bazel servers on these hosts run as the `buildkite-agent` user, and there are **two separate output roots** in play, so a restart needs to account for both:

1. **`/mnt/ssd/bazel/output_base`** — used by CI `mono` builds. `.ci.linux.startup.bazelrc` sets `startup --output_user_root=/mnt/ssd/bazel/output_base`, and `.buildkite/steps/ci-env.sh` passes `--bazelrc=.ci.linux.startup.bazelrc` as part of `CI_BAZEL_STARTUP_FLAGS` for every wrapped CI bazel invocation. Confirmed live: running jobs on `empiricist` had server processes with `--output_user_root=/mnt/ssd/bazel/output_base` and workspace directories under `/var/lib/buildkite-agent/builds/empiricist-{1,2}/flunge/mono`.
2. **`/var/lib/buildkite-agent/.cache/bazel`** — Bazel's ordinary default (`$HOME/.cache/bazel`, and the `buildkite-agent` systemd unit sets `HOME=/var/lib/buildkite-agent`), used by any bazel invocation that does _not_ go through the CI wrapper's startup flags (a manual `bazel` call on the host, or any code path `.buildkite/steps/ci-env.sh`'s comment warns about — one that doesn't read from `CI_BAZEL_STARTUP_FLAGS`). This directory exists and is populated (multiple `_bazel_buildkite-agent/<hash>` server dirs, tens of GB) on all three hosts, confirming it is genuinely in use, not just a theoretical fallback.

Restart both:

**Blunt (kills every Bazel server the `buildkite-agent` user owns, both roots at once):**

```sh
sudo pkill -u buildkite-agent -f 'A-server.jar'
```

**Graceful, per-workspace** (run from inside each workspace directory as `buildkite-agent`, once per output root/workspace you need to shut down — this only stops the server matching that workspace's specific flags, so it's the right choice if you need to avoid disturbing an in-flight build in the _other_ root):

```sh
sudo -u buildkite-agent bazel --output_user_root=/mnt/ssd/bazel/output_base shutdown
sudo -u buildkite-agent bazel shutdown   # default output root, i.e. ~/.cache/bazel
```

A killed/shut-down server restarts automatically and lazily on the next `bazel` invocation — there is no separate "start" step.

## Safe maintenance procedure

These are live CI hosts feeding a shared queue — a job can land mid-restart if you don't pause first. Before touching a host's Bazel state, kernel sysctls, or anything else that could disrupt an in-flight or about-to-land job:

```sh
# Pause every agent on the host you're about to touch — run it once per registration
# (empiricist has two: empiricist-1 and empiricist-2). <agent-id> is the UUID from
# `bk agent list --output json` (`.[] | {name, id}`), not the agent name.
bk agent pause <agent-id> --timeout-in-minutes <N>
```

For a remote worker, also follow the [sandbox fleet maintenance procedure](#automatic-linux-sandbox-sync-and-drift-reporting): pausing its own agents does not stop other agents sending it remote actions. Stop and disable the worker before removing its reporter from the fleet map, and restore the map before rejoining. The same section covers outages and adding or removing workers.

Pick `<N>` generously enough to cover the maintenance window — **pauses auto-expire on the timeout**, so an under-estimated window can let a job land while you're still mid-restart. When done:

```sh
bk agent resume <agent-id>
```

`bk agent list --output json` shows each agent's current `paused` / `paused_at` / `paused_by` / `paused_note` / `paused_timeout_in_minutes`, so you can confirm the pause took effect and see who paused it and why, before proceeding.

## Known inconsistency: buildkite-agent tag typo

`empiricist-1` and `empiricist-2` register with the `meta_data` tag `arg=amd64`, while `zoologist-1` and `diziet-1` register with `arch=amd64` (verified live via `bk agent list --output json`, 2026-07-27):

```
empiricist-1: queue=bazel-any, os=linux, arg=amd64,  host=empiricist
empiricist-2: queue=bazel-any, os=linux, arg=amd64,  host=empiricist
zoologist-1:  queue=bazel-any, os=linux, arch=amd64, host=zoologist
diziet-1:     queue=bazel-any, os=linux, arch=amd64, host=diziet
```

This is a real, live inconsistency in the agent bootstrap configuration on `empiricist`, not a typo in this document — it is recorded here deliberately rather than silently normalized, per the host-config-must-be-identical consequence above. It does not currently break scheduling (nothing in `.buildkite/pipeline.yml` selects on `arch=`), but it means `empiricist`'s two agents cannot be targeted by an `arch=amd64` tag selector the way `zoologist`/`diziet` can, and it is exactly the kind of drift that turns into a confusing failure later. Fixing the bootstrap config that sets this tag is host configuration change, out of scope for this doc-only runbook; whoever owns that config should correct `empiricist`'s tag to `arch=amd64` to match the other two hosts.

## Known inconsistency: BIOS version drift (diziet vs. zoologist)

`diziet` and `zoologist` are the same board (Intel NUC11PABi5) but are not on the same firmware: `diziet` is on BIOS `PATGL357.0051.2023.0420.1005` (dated 2023-04-20), while `zoologist` is on `PATGL357.0058.2025.1223.1053` (dated 2025-12-23) — nearly three years newer. See the [hardware inventory](#hardware-inventory) in "Power loss and unattended recovery" below for the full per-host BIOS table, including `empiricist`'s unrelated Beelink/AMI firmware.

This is the same trap as the `arch=` tag typo above, on firmware instead of agent metadata: a BIOS-version-dependent difference in behavior (power/ACPI settings, microcode, any firmware-level workaround) between two boards that are supposed to be identical would show up as a `diziet`-vs-`zoologist` flake, not as an obvious configuration bug. Updating `diziet`'s firmware to match `zoologist` is a host-configuration change requiring physical access to the BIOS setup menu (see below) and is out of scope for this doc-only runbook.

## Disk layout

All three hosts have the same two-disk shape:

- `/` — the boot/OS disk (`nvme0n1p2`, ~900 GB–950 GB depending on host), ext4.
- `/mnt/ssd` — a much larger secondary disk (`sda1`, 3.6 TB across all three hosts), ext4, mounted specifically to host Bazel's caches.

Bazel's CI-mode output root, disk cache, and repository cache are all pointed at `/mnt/ssd` rather than the boot disk:

- `startup --output_user_root=/mnt/ssd/bazel/output_base` (`.ci.linux.startup.bazelrc`)
- `build:ci-linux --disk_cache=/mnt/ssd/bazel/disk_cache` (`.ci.bazelrc`)
- `build:ci-linux --repository_cache=/mnt/ssd/bazel/repo_cache` (`.ci.bazelrc`)

This keeps Bazel's large, disk-hungry action cache and sandboxed build outputs off the smaller boot disk and on dedicated capacity sized for it. The disk cache's size-based GC cap is computed per host from that capacity (2880 GB on these 3.6 TB disks) rather than fixed in `.ci.bazelrc` — see "Disk-cache GC sizing" below. The age-based GC (60 days, `experimental_disk_cache_gc_max_age` in `.ci.bazelrc`) is fleet-wide.

## Disk-cache GC sizing

`.ci.bazelrc` sets `build:ci --experimental_disk_cache_gc_max_size=3T` fleet-wide. That value only ever fitted these three hosts' 3.6 TB disks, and it is the reason a smaller agent fills up: on a disk below 3 TB the size-based GC never fires and the cache grows until the disk is full. Incident (2026-10-28): a 500 GB Linux agent did exactly that, accumulated ~450 GB of disk cache, and stalled the merge queue — see "Disk-full symptom" below.

Since then `.buildkite/steps/ci-env.sh` sizes the cap to the host on every CI step:

- It reads the `build:ci-linux --disk_cache=` path out of `.ci.bazelrc` (so the cache location is still defined in one place), creates the directory if needed, and asks `df -P -k` for the total size of the filesystem holding it.
- The cap is **80% of that total**, rounded down to whole gigabytes, passed as `--experimental_disk_cache_gc_max_size` after `--config=ci-linux` on every CI bazel command (the wrapper in `ci-env.sh` and, via `REPOBIN_BAZEL_FLAGS`, repobin's own calls). A flag on the command line after `--config` overrides the rc file's value. The remaining 20% leaves room for what shares the filesystem — the output bases (~10 GB each, one per agent on the host), the repository cache — and for the cache overshooting the cap between GC passes, since GC only runs once the Bazel server has been idle for one minute (`experimental_disk_cache_gc_idle_delay` in `.ci.bazelrc`). That delay stays strictly below the 5-minute server idle TTL (`CI_BAZEL_MAX_IDLE_SECS`) so the GC pass can finish before the server exits.
- If the filesystem cannot be determined (the rc line is missing, the directory cannot be created, `df` fails or prints nothing usable), the step fails with a `[ci-env] error:` line. It never silently falls back to `3T`.
- `.ci.bazelrc` keeps `3T` as the fallback for bazel run by hand on a host with `--config=ci-linux`, which does not go through `ci-env.sh`. A hand-run command therefore makes the GC pass that follows it evict nothing — harmless, and the next CI job restores the computed cap — whereas a small fallback would evict most of a 3.6 TB host's cache.

The cap computation is covered by `//.buildkite/steps/tests:disk_cache_gc_cap_test`.

To verify on a host (from the agent's checkout under `/var/lib/buildkite-agent/builds/<agent>/flunge/mono`):

```sh
df -P -k /mnt/ssd/bazel/disk_cache        # the 1024-blocks total is the cap's input
bash -c 'source .buildkite/steps/disk-cache-gc-cap.sh &&
  ci_disk_cache_gc_cap_from_total_kb "$(ci_disk_cache_fs_total_kb /mnt/ssd/bazel/disk_cache)"'
grep -E "Disk cache garbage collector|Deleted [0-9]+ of [0-9]+ files" /mnt/ssd/bazel/output_base/*/java.log | tail
```

Every CI step also prints the value it computed at the top of its log (`--- [ci-env] disk cache /mnt/ssd/bazel/disk_cache: filesystem is 3600 GB, GC cap 2880G (80%)`), and the `java.log` grep shows the GC actually running (`Deleted N of M files, reclaimed ...`).

### Disk-full symptom: agent connected, jobs stuck in "accepted" with empty logs

A Linux agent whose disk has filled up does **not** drop offline. It stays connected in Buildkite and keeps accepting `bazel-any` jobs, which then sit in "accepted" with empty logs instead of running; the merge queue stalls behind them. If you see that pattern, check the disks first:

```sh
df -h /mnt/ssd /
du -sh /mnt/ssd/bazel/disk_cache /mnt/ssd/bazel/output_base /mnt/ssd/bazel/repo_cache \
  /var/lib/buildkite-agent/.cache/bazelcache /var/lib/buildkite-agent/.cache/bazel
```

The cache cap is computed from the disk size, so if `/mnt/ssd` is full the CI disk cache should not be the reason any more — look at what else grew (`/var/lib/buildkite-agent/.cache/bazelcache` is the off-CI disk cache, 250G-capped, and `.cache/bazel` the default output base; both fill when a bazel call bypasses the CI flags), or check whether the host's CI steps are actually going through `.buildkite/steps/ci-env.sh` (the `[ci-env] disk cache ...` line should be in every step log). If the disk cache itself is what filled the disk, a one-time `sudo rm -rf /mnt/ssd/bazel/disk_cache` frees it and the next build repopulates it; the computed cap keeps it from recurring, so do not add a cron job for this.

## Deploy-key posture

Per `.buildkite/README.md` ("Pushing from CI"), pushes from Linux Buildkite agents to `spinyfin/mono` succeed reliably: `spinyfin/mono` has zero deploy keys registered, and sampling `checkleft-release.sh`'s `prepare` phase across builds 1250–1368 in `mono-checkleft-release`'s history shows it landing on a Linux agent (`zoologist-1`, `diziet-1`, `empiricist-1`/`empiricist-2`) in every sampled build, always succeeding — no push failure attributable to a read-only deploy key has been observed. What is unconfirmed is the exact credential mechanism Linux agents push with (root access would be needed to inspect `buildkite-agent`'s `~/.ssh` from the host side — see "Needs operator input"), not whether pushes work. See the README's "Pushing from CI" section for the full detail.

## Bazel startup rc files

- `.ci.linux.startup.bazelrc` — Linux-only, sets the `/mnt/ssd` output root (see "Disk layout" above). Read by `.buildkite/steps/ci-env.sh` when `OS_TYPE=linux`.
- `.ci.darwin.startup.bazelrc` — the macOS equivalent; sets the darwin output root to `/private/var/tmp/bazel_darwin_ci_output_base`. That path must stay on case-insensitive APFS and remain mounted (it may be a symlink onto an external disk; internal vs external is not the constraint — see [`tools/remote-execution/disk-budget.md`](../tools/remote-execution/disk-budget.md), "Close the shortfalls"). The resolved target's File System Personality must be plain `APFS`, not `Case-sensitive APFS` (`diskutil info <volume> | grep 'Personality:'`). macOS bundle loading assumes case-insensitive path lookups. Pointing the output root at a then-case-sensitive `/Volumes/ssd` is what broke `mac-app-build` under Xcode 26.5 and was deliberately reverted; `/Volumes/ssd` is case-insensitive APFS on every Mac CI host now. See the comment in that file. The macOS Xcode pin is in `.ci.bazelrc` (`build:ci-darwin`), not here — out of this doc's scope.
- Both are startup-option `.bazelrc`s specifically because `--output_user_root` (and similar) must be a **startup** flag, not a build flag — see the comment in `.buildkite/steps/ci-env.sh` explaining why `CI_BAZEL_STARTUP_FLAGS` is the single source of truth every CI code path must read from, to avoid two daemons running against the same output base at once.

## Remote execution workers

The three hosts are also the remote workers that the Linux agents send their bazel actions to, tests included (what a step sends, and when, is in [`README.md`](README.md), "Remote execution on Linux agents"). This is separate from the Buildkite agent: it runs as the login user, not as `buildkite-agent`, and needs no root.

- **What runs where.** Every host runs a NativeLink worker as a systemd user unit, `nativelink-worker.service`. The hub (scheduler, CAS and action cache) is the one that also serves the macOS workers, [`tools/remote-execution/README.md`](../tools/remote-execution/README.md); the Linux pool had a hub of its own, `nativelink-hub.service` on one of these hosts, until 2026-11-22. Lingering is enabled for the user (`loginctl enable-linger`), so the units start at boot without a login.
- **Files.** Everything is under `~/nativelink/` on each host: the `nativelink` binary, `worker.json5`, the per-action sandbox `action-sandbox.sh`, and — on `empiricist`, `zoologist` and `diziet` — the worker's store and work directory under `worker-v1.8/` (on the boot disk, not `/mnt/ssd`, which only `buildkite-agent` can write on those hosts). On `headcrash`, the store and work directory live under `/mnt/ssd/nativelink-linux-worker/v1.8/` (owned and writable by `bduff`). The host that ran the old hub still has its `hub.json5` and its stores under `hub/`, which nothing reads. The units are in `~/.config/systemd/user/`.
- **Per-host worker settings.** Per-host worker inventory (slots, store cap, store path, hub address, and remote-cache compression) is declared in [`tools/remote-execution/nativelink/release/hosts.json`](../tools/remote-execution/nativelink/release/hosts.json) and rolled out via the gated Buildkite release pipeline documented in [`tools/remote-execution/nativelink/release/README.md`](../tools/remote-execution/nativelink/release/README.md). The Linux base config and `headcrash`-specific cgroup/unit files are versioned in [`tools/remote-execution/nativelink/headcrash-worker/`](../tools/remote-execution/nativelink/headcrash-worker/): `worker.json5` (`max_inflight_tasks` and `cpu_count` 16; `release/config.py` substitutes each Linux host's `hosts.json` slots into those fields), the user unit, `60-v1.8.conf` and `memory.conf` (`MemoryHigh=32G`, `MemoryMax=36G`, `OOMScoreAdjust=300`). Host-only system-unit drop-ins for Buildkite, Grafana, Prometheus and otelcol-contrib live under `headcrash-worker/host/`. `headcrash` also runs the hub (a system unit, `OOMScoreAdjust=-900`), so its worker is capped to keep an overrun inside the worker's cgroup. The other hosts differ and do not copy `headcrash`'s resource limits: `empiricist` runs 20 slots, `zoologist` runs 3, and `diziet` runs 2. Swap on `headcrash` is `/swap.img` (8G) plus `/swap2.img` (24G) in `/etc/fstab`; the other hosts are not set up that way. See [`tools/remote-execution/README.md`](../tools/remote-execution/README.md), "The hub unit and the host's memory".
- **Status and logs.** `systemctl --user status nativelink-worker` and `journalctl --user -u nativelink-worker`. A worker logs `Worker registered with scheduler` when it has joined. Over ssh, set `XDG_RUNTIME_DIR=/run/user/$(id -u)` first if `systemctl --user` cannot find the bus.
- **Sandbox.** `worker.json5` names `~/nativelink/action-sandbox.sh` as the worker's `entrypoint`, with `additional_environment: { NL_ACTION_DIRECTORY: "action_directory" }`, so the worker runs every action through it. The script is a copy of [`tools/test-sandbox/linux_remote_action_sandbox.sh`](../tools/test-sandbox/linux_remote_action_sandbox.sh) and must stay identical to it: `ci-remote-linux` sends tests to the workers on the strength of what that script enforces. The [main-only sync timer](#automatic-linux-sandbox-sync-and-drift-reporting) maintains this copy; the worker reads it for each action, so no restart is needed. The [manual install](#automatic-linux-sandbox-sync-and-drift-reporting) remains the recovery fallback. It needs `bwrap` (the `bubblewrap` package) and the unprivileged user namespaces described above. A worker without the entrypoint runs tests with no isolation at all and must not be registered with the endpoint the agents use. After installing it on a worker, or changing the script, run the gate in `tools/test-sandbox/README.md`, "Remote execution on Linux workers", against that worker.
- **Naming one worker.** Each worker declares a `worker-host` platform property with its own name. Nothing asks for it in normal use. A build that adds `--remote_default_exec_properties=worker-host=<name>` to the flags `ci-remote-linux` expands to (the flag accumulates, so `OSFamily=linux` stays) executes only on that worker, which is how the gate is run against each one. The scheduler matches it exactly and refuses to register a worker without one, or without `worker_tier: local` and `local_only: 1` ([`tools/remote-execution/README.md`](../tools/remote-execution/README.md), "Azure Spot spillover").
- **Slots.** `max_inflight_tasks` in `worker.json5`, with `cpu_count` under `platform_properties` kept equal to it (both rendered from `hosts.json` `slots` by `release/config.py`). Size it by RAM, not cores, for the reason `/etc/bazel.bazelrc` gives for `--jobs`: a rustc can peak at 2-3 GB. Tests take slots too, and a test action's `/tmp` is a tmpfs, so what a test writes there counts against the host's RAM. The hub's `property_modifier` defaults omitted `cpu_count` to `1` after action-digest computation (without changing cache keys), so while every action uses 1 CPU both limits match, and an action that explicitly requests more (such as `cpu_count=4`) takes real capacity from the worker and displaces ordinary actions; hosts with fewer slots than requested (such as `zoologist` at 3 and `diziet` at 2) are skipped for that action. To keep multi-CPU actions from starving behind 1-CPU backfill, the hub enables `reservation_hold`, which can deliberately hold one matching Linux worker idle from new 1-CPU work while it drains enough CPUs. See [`tools/remote-execution/README.md`](../tools/remote-execution/README.md), "Slots and CPU counts".
- **Routing.** The hub's scheduler matches the `OSFamily` property exactly, each worker here declares `OSFamily: linux`, and `ci-remote-linux` tags every action with it. The macOS workers are on the same scheduler and declare `macos`; the hub schedules an action that names no `OSFamily` as a macOS action. A Linux worker must therefore declare `OSFamily: linux` and nothing else, or it is offered either nothing or the wrong builds. [`tools/remote-execution/README.md`](../tools/remote-execution/README.md), "Routing", has the table and how it was tested. In `worker.json5` the hub is named by the address the hub's host publishes for the role (the three `grpc://` addresses), and each worker sets `name` to its host name and a hyphen so the hub's worker listing says which host a worker is.
- **Version.** The hub and workers all build from the same pinned `spinyfin/nativelink` fork commit (`nativelink 1.8.6+spinyfin.c19612069f4c`; [`tools/remote-execution/README.md`](../tools/remote-execution/README.md), "Version and fork changes"). Binaries are built with [`tools/remote-execution/nativelink/build-worker.sh`](../tools/remote-execution/nativelink/build-worker.sh) and deployed through the gated Buildkite release pipeline ([`tools/remote-execution/nativelink/release/README.md`](../tools/remote-execution/nativelink/release/README.md)), which installs the active worker binary at `~/nativelink/nativelink` and activates it via `~/.config/systemd/user/nativelink-worker.service.d/90-release.conf` (with `~/nativelink/release-state.json` recording the active release version). The scheduler's timeouts are the shared hub's, set and explained in that README.
- **Why not 1.6.6.** On 2026-11-20 one worker's store kept an index entry for a small script that every sandboxed test stages, after the file itself was gone. The worker failed every test it was sent (`executable-variant copy failed … NotFound`), at once, so it was always free and took the retries too: 31 of 95 Linux CI jobs failed over seven hours, with the pool nearly idle. 1.6.6 has the eviction race that leaves such an entry; 1.8.6 closes it, and the fork makes a worker fetch a blob again when an entry has no file, whatever left it that way. If it is ever seen again, `journalctl --user -u nativelink-worker | grep -c 'executable-variant copy failed'` on each host finds the worker (thousands of lines for one digest), and restarting that worker clears it.
- **The release binary cannot look up `.local` names.** It is statically linked and does not use the host's name service, so it resolves only what DNS and `/etc/hosts` know. That does not matter for the hub, which connects to nothing. A worker built by `build-worker.sh` links the host's libc and resolves the names its config uses. Do not start a worker from the release tarball with a `.local` hub address: it logs `failed to lookup address information` and never registers.
- **Store size.** `eviction_policy.max_bytes` in `worker.json5` is 150 GB. The executable copies in `<content_path>.exec` are not counted against it and are about as large again, so a full store takes about twice that on disk.
- **Restarting.** `systemctl --user restart nativelink-worker` fails the actions that worker is running, and the client is not given another try: the step fails with `(Exit 9)` on whatever was in flight. Restart a worker only when its work directory is empty, or with the Linux agents paused. Restarting the hub fails every remote step in flight, macOS and Linux, and a step that starts while the hub is down fails too (`UNAVAILABLE`, or `Failed to query remote execution capabilities`): a restart takes ten to twenty seconds with a full store. Wait until no agent on either operating system is running a job. The workers register again by themselves when the hub is back.
- **Turning an agent's remote execution on or off.** An agent executes remotely when its `environment` hook exports the endpoint, which needs root because `/etc/buildkite-agent/hooks/` belongs to `buildkite-agent`:

  ```sh
  # /etc/buildkite-agent/hooks/environment (mode 0755, owner buildkite-agent)
  export CI_BAZEL_REMOTE_EXECUTOR="grpc://<hub host>:<port>"
  ```

  It takes effect from the agent's next job. Remove the line to return that agent to local builds, again from its next job and with no merge. With the hub unreachable an agent falls back to building locally by itself and annotates the build.

- **Same toolchain everywhere.** A worker runs an action with the compiler path the agent recorded (`/usr/bin/gcc` and its include directories). Upgrade the compiler, or the distribution, on all three hosts together, with the agents paused. A host that differs produces failures that look like flakiness, as described under "Host inventory".
- **Trust boundary.** An action runs as the login user, but inside the sandbox above: it can write only to its own action directory, `/tmp` and `/dev/shm`, it has no network unless it opted in, and it cannot see `/home` or reach the sockets under `/run` (the user's D-Bus and systemd instances, ssh and gpg agents). What it keeps is read access to whatever else that user can read on the host, the host's CPU and memory, and the kernel's attack surface from inside an unprivileged user namespace. Bazel's `linux-sandbox` leaves an action on an agent with the same three.
- **The zig cache.** The musl toolchain (`hermetic_cc_toolchain`) keeps a compiler cache at a fixed host path, `/tmp/zig-cache` unless the client's environment overrides it. Inside the sandbox `/tmp` is private to the action, so the cache starts empty for every action that uses zig and is thrown away with it. That costs time on the few actions that link with zig and keeps one action from planting cache entries for another. A `~/.bazelrc` that points `HERMETIC_CC_TOOLCHAIN_CACHE_PREFIX` somewhere outside `/tmp` makes every zig action fail on a worker, because the path is read-only there: run manual remote builds with `--nohome_rc` if the login user has one.

### Automatic Linux sandbox sync and drift reporting

Install these units once on **every eligible Linux worker, including empiricist, zoologist, headcrash, diziet and ethicsgradient**, as the user that owns `~/nativelink/` and runs its worker, from an up-to-date checkout of **main**. The sandbox entrypoint itself is always downloaded from **main**. The repository is public: the sync program fetches the fixed `https://raw.githubusercontent.com/spinyfin/mono/refs/heads/main/tools/test-sandbox/linux_remote_action_sandbox.sh` URL with normal TLS verification. No GitHub credential, SSH key, release publication, or branch parameter is needed. Redirected downloads are rejected. GitHub's raw-content cache can briefly delay convergence; the five-minute timer tries again. A failed fetch or validation logs an error in the journal, fails the service and retains the installed copy.

The sync validates `bash -n`, executable `/usr/bin/bwrap`, and a small self-test through the candidate in both build and test modes (private network/PID namespaces, hidden `/home` sentinel and D-Bus socket, denied writes outside `/home` and the action directory, writable action and `/tmp`, umask). It stages on the destination filesystem, saves `action-sandbox.sh.previous`, and atomically renames the validated candidate over the entrypoint. The previous copy changes only when installing a different copy or repairing its executable bit. Syncs serialize with a file lock. There is no unsandboxed fallback, and no worker restart is required.

Run these commands on each host, substituting the absolute path to an up-to-date checkout of `main` and that host's private IP address. Python 3, bash and bubblewrap must already be installed. Keep the status port reachable only from CI agents on the trusted private network; it is read-only, unauthenticated HTTP and is not an attestation against a compromised host. Verify `worker.json5` still names this user's `~/nativelink/action-sandbox.sh` as its entrypoint before enabling the units.

```bash
checkout=/absolute/path/to/mono
private_ip=REPLACE_WITH_THIS_WORKERS_PRIVATE_IP
install -d -m 755 "$HOME/nativelink" "$HOME/.config/systemd/user"
install -m 755 "$checkout/tools/remote-execution/nativelink/sandbox-sync.py" "$checkout/tools/remote-execution/nativelink/sandbox-status.py" "$HOME/nativelink/"
install -m 644 "$checkout/tools/remote-execution/nativelink/linux_worker_runtime.py" "$checkout/tools/remote-execution/nativelink/linux_runtime_tools.json" "$checkout/tools/remote-execution/nativelink/worker_identity.py" "$HOME/nativelink/"
install -m 644 "$checkout/tools/remote-execution/nativelink/nativelink-sandbox-sync.service" "$checkout/tools/remote-execution/nativelink/nativelink-sandbox-sync.timer" "$checkout/tools/remote-execution/nativelink/nativelink-sandbox-status.service" "$HOME/.config/systemd/user/"
printf 'NL_SANDBOX_STATUS_BIND=%s\n' "$private_ip" > "$HOME/.config/nativelink-sandbox-status.env"
systemctl --user daemon-reload
# Smoke test: run the sync once and verify its bwrap self-test succeeds on this host
# before enabling the timer.
systemctl --user start nativelink-sandbox-sync.service
journalctl --user -u nativelink-sandbox-sync.service -n 20 --no-pager
# Confirm the log shows "installed main sha256=..." or "main already installed and validated".
systemctl --user enable --now nativelink-sandbox-sync.timer nativelink-sandbox-status.service
systemctl --user status nativelink-sandbox-sync.service nativelink-sandbox-sync.timer nativelink-sandbox-status.service
curl --fail "http://$private_ip:9787/sandbox"
curl --fail "http://$private_ip:9787/runtime"
```

The user manager must stay alive after logout (`loginctl show-user "$USER" -p Linger`; the repo owner can enable it with `sudo loginctl enable-linger "$USER"` if needed). Allow TCP 9787 from CI agents in the host/network firewall. On **every Linux CI agent**, add this environment variable to its existing Buildkite environment hook, substituting the private addresses and adding every eligible temporary worker:

```bash
export CI_LINUX_SANDBOX_STATUS_URLS='{"empiricist":"http://EMPIRICIST_PRIVATE_IP:9787/sandbox","zoologist":"http://ZOOLOGIST_PRIVATE_IP:9787/sandbox","headcrash":"http://HEADCRASH_PRIVATE_IP:9787/sandbox","diziet":"http://DIZIET_PRIVATE_IP:9787/sandbox","ethicsgradient":"http://ETHICSGRADIENT_PRIVATE_IP:9787/sandbox"}'
```

Every Linux step that selects remote execution now checks all configured reporters before its first Bazel invocation, including the repobin bootstrap. Up to four parallel GETs hash the installed file afresh, use no proxy and take at most a five-second socket timeout per host under normal network failure. They do not alter any Bazel cache settings. The gate fetches `main` explicitly from `origin` (30-second timeout per attempt, one retry), prints the fetched commit SHA, and reads that commit's `tools/test-sandbox/linux_remote_action_sandbox.sh`. Fetch failures fail closed without using a stale ref or the checkout copy. This supplies the expected hash, matching what the main-only worker sync installs; when a branch edits the sandbox script, the gate prints a non-failing notice and still strictly enforces that all configured hosts match the fetched main commit. A mismatch prints the host, expected SHA-256 and installed SHA-256; unavailable/missing files report `installed=unavailable`. If `CI_LINUX_SANDBOX_STATUS_URLS` is entirely unset or empty the gate expands the Buildkite log group, prints a loud warning naming the variable and this section (and posts a Buildkite warning annotation when `buildkite-agent` is available), and skips the check (it never falls back to unsandboxed execution). Once the variable is set it is fully strict: it must be a nonempty map of active worker names to `/sandbox` URLs, and an invalid URL, a wrong hostname, a non-executable script, or an unreachable reporter expands the log group and fails the step instead of silently selecting local execution. Local and macOS steps are unaffected. Reported hostnames must match their map keys. The map is the authoritative active fleet inventory; the gate prints those names on every run. This gate is cheap host-state observation, not a sandbox behavioral proof and not a guarantee against a file changing after the check.

**Enabling the gate:** automatic sync is inactive until the units are installed and enabled on the hosts. The CI gate is non-enforcing (warn and skip) until the CI agent environment hook exports `CI_LINUX_SANDBOX_STATUS_URLS`; once exported it is enforcing and fails closed on any drift or unreachable reporter. Enable in order: first install the deployment files from an up-to-date checkout of **main** on all the hosts, run the sync smoke test (`systemctl --user start nativelink-sandbox-sync.service`) and confirm it passes in the journal, then enable the timer and status service and confirm each reporter answers; only then add the export to the agent environment hook. No host is changed by CI. This gate is separate from [shared Linux test keys](#shared-linux-test-keys): neither needs the other's variables, and turning on sharing does not turn on this gate.

**Maintenance, outages, and fleet changes:** keep the map aligned with workers that the hub can schedule. Removing a host from the map does not drain it. For planned maintenance, pause its Buildkite agents as described in [Safe maintenance procedure](#safe-maintenance-procedure), wait for its remote actions to finish, then stop and disable `nativelink-worker.service` as its owning user (`systemctl --user disable --now nativelink-worker.service`). Confirm the hub no longer lists that worker as connected before removing its key from the environment hook on every Linux CI agent. Leave the other keys intact; do not unset the variable or use an empty map. The change takes effect on each agent's next job, so jobs with the old map may still fail until restarted.

For an outage, first confirm the host is disconnected at the hub and prevent it from automatically rejoining (disable its worker service when reachable, or block its worker-to-hub connection at the network boundary). Then remove its key from all agent hooks. A disconnected host must not return to service while absent from the map. For permanent removal, keep the worker disabled and remove its reporter/sync units after removing the key. No source-code host list needs changing.

To add or return a worker, keep its worker service disabled while installing the sandbox, sync, and reporter, and verify the live reporter against freshly fetched main. Add its short hostname and reporter URL to every agent hook before enabling the worker (`systemctl --user enable --now nativelink-worker.service`); finish or restart jobs that inherited the old map first. Run the per-worker behavioral gate before admitting normal workloads. A reporter can run while its worker is stopped, so the added map entry can be checked before scheduling resumes. Resume paused agents after verification.

Status and recovery:

```bash
systemctl --user list-timers nativelink-sandbox-sync.timer
journalctl --user -u nativelink-sandbox-sync.service -u nativelink-sandbox-status.service -n 100 --no-pager
systemctl --user start nativelink-sandbox-sync.service
```

For an emergency rollback, stop the timer **and any running sync** first, then copy the retained previous file into a sibling temporary file and rename it atomically. Do not remove the entrypoint. CI will correctly continue to fail drift while the rollback differs from `origin/main`. Revert/fix the sandbox on main before resuming the timer; never configure the sync to install a feature branch.

```bash
systemctl --user stop nativelink-sandbox-sync.timer nativelink-sandbox-sync.service
rollback=$(mktemp "$HOME/nativelink/.sandbox-rollback.XXXXXX")
install -m 755 "$HOME/nativelink/action-sandbox.sh.previous" "$rollback" && bash -n "$rollback" && mv -f "$rollback" "$HOME/nativelink/action-sandbox.sh"
# After main is fixed and the per-worker gate below passes:
systemctl --user start nativelink-sandbox-sync.service
systemctl --user start nativelink-sandbox-sync.timer
```

Manual fallback, from a verified main checkout while the timer/service are stopped: `install -m 755 "$checkout/tools/test-sandbox/linux_remote_action_sandbox.sh" "$HOME/nativelink/action-sandbox.sh"`. Prefer the sync service when available for its validation and atomic replacement. After a manual install, automatic update, rollback, or any script change, run the **per-worker behavioral gate** in `tools/test-sandbox/README.md`, “Remote execution on Linux workers”, on all affected workers. Hash agreement and the quick sync self-test do not replace that gate. Right after merging a sandbox change to `main`, builds may briefly fail drift until the five-minute sync timer converges (or run `systemctl --user start nativelink-sandbox-sync.service` on each host and retry); never install a feature branch on production workers.

### Shared Linux test keys

A Linux test that runs on a worker can be keyed by the worker pool's tools, so that one agent's result is reused by the others, or by the submitting agent's own tools, so that it is not. Each remote Linux CI step chooses before its first Bazel call, and prints the choice:

```text
[ci-env] shared Linux test keys are ON: every Linux worker that can take work reported its tools.
[ci-env] shared Linux test keys are OFF for this step: <reason>. Using this agent's own fingerprint.
```

OFF is safe: it is how CI worked before sharing existed. It never fails a step, and it also posts a Buildkite warning annotation. Sharing is on when the scheduler's worker list can be read and every Linux worker on it answers with a complete report. An offline worker drops off that list (within about 30 seconds) and does not stop sharing. Each worker's report includes its kernel release and a digest of its installed packages, so a worker leaving or returning normally changes the shared key. [Worker tools and shared test keys](../tools/test-sandbox/README.md#worker-tools-and-shared-test-keys) describes what is in the key.

**Until the repo owner does the steps below, every step prints OFF.** Do them one host at a time, in this order. No step needs a pause, a worker restart or a drain, and stopping half way leaves CI working with sharing off. Nothing has to be switched on at the end: sharing starts with the first step that finds every worker reporting. As checked on 2026-12-26, no host runs the reporter yet, and `tmux` is missing on empiricist, zoologist and diziet.

**1. Reporter, on each worker.** Do headcrash first, then empiricist, zoologist, diziet and ethicsgradient. Log in as the user that owns `~/nativelink/`, with an up-to-date checkout of `main`:

```bash
checkout=/absolute/path/to/mono
private_ip=REPLACE_WITH_THIS_HOSTS_PRIVATE_IP
command -v tmux || sudo apt-get install -y tmux
install -d -m 755 "$HOME/nativelink" "$HOME/.config/systemd/user"
source="$checkout/tools/remote-execution/nativelink"
install -m 755 "$source/sandbox-status.py" "$HOME/nativelink/"
install -m 644 "$source/linux_worker_runtime.py" "$source/linux_runtime_tools.json" "$source/worker_identity.py" "$HOME/nativelink/"
install -m 644 "$source/nativelink-sandbox-status.service" "$HOME/.config/systemd/user/"
printf 'NL_SANDBOX_STATUS_BIND=%s\n' "$private_ip" > "$HOME/.config/nativelink-sandbox-status.env"
sudo loginctl enable-linger "$USER"
systemctl --user daemon-reload
systemctl --user enable nativelink-sandbox-status.service
systemctl --user restart nativelink-sandbox-status.service
```

Allow TCP 9787 from the CI agents only. The reporter is read-only, unauthenticated HTTP on the private network.

Check, from a _different_ Linux agent: `curl --fail http://PRIVATE_IP:9787/runtime` prints one JSON object with `"host"` set to that worker's short name, and `"tmux"` has a `sha256`.

Undo: `systemctl --user disable --now nativelink-sandbox-status.service`, then delete the unit, `~/.config/nativelink-sandbox-status.env` (and on headcrash `nativelink-sandbox-status-hub.env`) and the four files. If `CI_LINUX_SANDBOX_STATUS_URLS` is set on the agents, remove it first, because that gate fails when a reporter is gone.

**2. Worker list, on headcrash only.** Headcrash also runs the hub. The hub's own worker list is on a loopback-only port because that port can also drain workers, so the reporter reads it there and passes on just the names of the Linux workers that can take work. The setting goes in its own file, which the sandbox install blocks do not rewrite:

```bash
. "$HOME/nativelink-macos-hub/hub.env"
printf 'NL_HUB_ADMIN_LISTEN=%s\n' "${NL_HUB_ADMIN_LISTEN:-127.0.0.1:50071}" > "$HOME/.config/nativelink-sandbox-status-hub.env"
systemctl --user restart nativelink-sandbox-status.service
```

Check, from a different Linux agent: `curl --fail http://HEADCRASH_PRIVATE_IP:9787/workers` prints `{"schema": 1, "workers": [...]}` naming every connected Linux worker and no Mac.

Undo: delete that file and restart the service.

**3. Settings, on each Linux agent.** Add both lines to `/etc/buildkite-agent/hooks/environment`, with the real addresses and the same values on every agent. Use the private address for headcrash on headcrash too:

```bash
export CI_LINUX_WORKERS_URL='http://HEADCRASH_PRIVATE_IP:9787/workers'
export CI_LINUX_RUNTIME_URLS='{"empiricist":"http://EMPIRICIST_PRIVATE_IP:9787/runtime","zoologist":"http://ZOOLOGIST_PRIVATE_IP:9787/runtime","headcrash":"http://HEADCRASH_PRIVATE_IP:9787/runtime","diziet":"http://DIZIET_PRIVATE_IP:9787/runtime","ethicsgradient":"http://ETHICSGRADIENT_PRIVATE_IP:9787/runtime"}'
```

Check: the next remote Linux step on that agent prints the ON line. If it prints OFF, the reason names the worker or the setting to fix. The same check without a build, from a checkout with both variables exported: `python3 tools/remote-execution/nativelink/linux_worker_runtime.py collect` prints the identity, or the reason.

Undo: delete the two lines. The agent's next job uses its own fingerprint again. Doing this on every agent turns sharing off completely.

**Afterwards:**

- **Upgrading a worker's packages or kernel:** drain it first ([Safe maintenance procedure](#safe-maintenance-procedure)), let running builds finish, then upgrade. A step that recorded that worker's old tools and reads it again fails with `Linux worker runtime drift since this step started`; restart it and it uses the new key. The upgrade itself needs no change here.
- **A worker goes offline, or comes back:** nothing to do. Running steps keep their key and later steps ignore an offline worker. A running step that did not record a returning worker derives a new shared key that includes it, or uses its agent's own fingerprint if it cannot, and carries on. Only a recorded worker that reports something different fails a step. If it is still connected to the scheduler but its reporter is down, running steps print a warning and new steps print OFF until the reporter is back.
- **Adding a worker:** do step 1 on it, add it to `CI_LINUX_RUNTIME_URLS` on every agent, wait for the jobs that started before that edit to finish, then connect it to the hub. A job that does not have it in the setting fails with the drift message once the worker can take work, and until the setting is updated new steps print OFF.
- **When `linux_runtime_tools.json`, `linux_worker_runtime.py`, `worker_identity.py` or `sandbox-status.py` changes on `main`:** repeat the step 1 `install` and `restart` commands on each worker. The sync timer does not update them. Steps print OFF until every worker matches.

## Other configuration observed

- **systemd unit**: `buildkite-agent.service` (plain, not the `buildkite-agent@.service` template) runs as `User=buildkite-agent`, `Environment=HOME=/var/lib/buildkite-agent`, `ExecStart=/usr/bin/buildkite-agent start` on all three hosts. `empiricist`'s second agent registration (`empiricist-2`) is **not** a second systemd unit instance — both `empiricist-1` and `empiricist-2` come from the single running `buildkite-agent start` process (confirmed via `ps aux`: one process, two Bazel server children with distinct `--workspace_directory=.../empiricist-{1,2}/flunge/mono`). The exact mechanism (multiple `spawn`s configured in `buildkite-agent.cfg`) could not be confirmed without root — see "Needs operator input".
- **Hooks**: `/etc/buildkite-agent/hooks/` on all three hosts contains only the stock `*.sample` files — no active custom hooks (`checkout`, `command`, `environment`, etc.) are configured on any of the three Linux agents.
- **Stale build directories**: `zoologist` has a leftover `/var/lib/buildkite-agent/builds/zoologist-2/` (a `mono` checkout, last touched 2026-06-05) and `diziet` has a leftover `/var/lib/buildkite-agent/builds/diziet-2/` (a `flunge-ci` checkout, last touched 2026-06-14). Neither corresponds to a currently-registered agent in `bk agent list` — these are checkouts left behind by a previously-registered second agent slot on each host that no longer exists. They are not part of the current live agent inventory; do not treat their presence as evidence of a second active agent on those hosts.
- **Bazel version**: all three hosts run bazelisk via `/usr/bin/bazel`. Outside a workspace this resolves to bazelisk's own default — but that fallback is not what CI runs. Inside the actual agent checkout (e.g. `/var/lib/buildkite-agent/builds/empiricist-1/flunge/mono`), `bazel --version` reports the repository pin in `.bazelversion` (currently `9.3.3`). Debugging a version-specific sandbox/strategy issue should reason about that pin, not bazelisk's default.
- **OS**: Ubuntu 26.04 LTS ("resolute") on all three hosts, kernel `7.0.0-22-generic` (`empiricist`/`zoologist`) or `7.0.0-28-generic` (`diziet`).
- **Open question — `diziet`'s unexplained 2026-08-21 outage**: `diziet`'s previous boot ended uncleanly at 2026-08-21 12:33:28, two days before the 2026-08-23 power-loss incident described below, and it was the only one of the five `bazel-any` hosts (three Linux, two macOS) to go down that day — neither macOS agent rebooted on 2026-08-21, so this was not a house-wide power event. This has not been diagnosed. Candidate causes, none confirmed: a separate outlet or power strip for `diziet` that lost power independently, a hard hang unrelated to power, or a PSU/barrel-jack fault. Do not attribute it to any of these without further evidence.

## Power loss and unattended recovery

This section exists for the same reason the rest of this runbook does (see the incident preamble at the top): the fleet's firmware AC-restore behavior is a real, currently-undocumented source of divergence between hosts, and it directly caused a multi-day outage that could only be resolved by physically walking up to three machines. Host facts below were gathered by read-only inspection over SSH on 2026-09-02/2026-09-03, the same way as the rest of this document; the ones that genuinely require physical BIOS access are called out as such rather than guessed.

### Incident: the 2026-08-23 outage and its 10-day tail

AC power to the office returned at approximately **Sun 2026-08-23 04:35 PDT**. The two macOS `bazel-any` agents (`anaplian`, `skaffen`) powered on unattended within about a minute of that. The three Linux `bazel-any` hosts did not: they stayed off until someone physically pressed their power buttons on **Wed 2026-09-02, 19:09–19:11 PDT** — a 3-second gap between the first two presses and a 36-second gap before the third, consistent with sequential hand presses rather than a second AC-restore event.

`journalctl --list-boots` on each host (note: `last` is **not installed** on any of the three, which is why `--list-boots` is the tool — see the recovery checklist below):

| Host         | Previous boot ended | Current boot began  | Off for   |
| ------------ | ------------------- | ------------------- | --------- |
| `diziet`     | 2026-08-21 12:33:28 | 2026-09-02 19:09:52 | 12.3 days |
| `empiricist` | 2026-08-23 01:15:22 | 2026-09-02 19:10:31 | 10.7 days |
| `zoologist`  | 2026-08-23 01:11:31 | 2026-09-02 19:09:55 | 10.7 days |

All three previous boots ended uncleanly — the journal simply stops mid-activity, with no shutdown sequence recorded — and no boot occurred on any of the three hosts between the outage and the 2026-09-02 physical recovery.

### Hardware inventory

Not previously recorded anywhere in this runbook — the "OS layout" and "other configuration" sections above describe disks, OS and kernel, but never what the machines physically are. This matters operationally because it determines the BIOS menu path below, and it rules out any remote fix: whatever the box is, there is no way to power it on except by being in front of it (see "No BMC" below).

| Host         | Model                     | Board      | BIOS version                                     | BIOS date  |
| ------------ | ------------------------- | ---------- | ------------------------------------------------ | ---------- |
| `diziet`     | Intel NUC11PAHi5          | NUC11PABi5 | `PATGL357.0051.2023.0420.1005`                   | 2023-04-20 |
| `zoologist`  | Intel NUC11PAHi5          | NUC11PABi5 | `PATGL357.0058.2025.1223.1053`                   | 2025-12-23 |
| `empiricist` | Beelink SER mini-PC (AMD) | —          | AMI BIOS `HPT.2xx.SERMP.V035.P8C0M0C15.07.BLink` | 2025-12-16 |

See "Known inconsistency: BIOS version drift" above for why `diziet` and `zoologist` sharing a board but not a firmware version matters.

### The firmware AC-restore policy is a fleet invariant — and it is not readable or settable from the OS

Every modern x86 BIOS/UEFI has a setting that decides what the machine does when AC power returns after a loss: stay off, power on, or resume whatever state it was last in. **This setting could not be read from any of the three Linux hosts over SSH — there is no supported OS-level read path for it (see "No BMC" below) — so its current value is not stated here as a fact.** What can be stated as fact is the observed behavior, and it differs by host: `empiricist` and `zoologist` were up and running until the outage itself (their journals stop at 2026-08-23 01:15:22 and 01:11:31 respectively — see the boot table above), AC returned at a known time, and neither powered back on. That is consistent with their AC-restore policy being set to something other than "power on" (or with a firmware bug that produces the same symptom), but it is an inference from behavior, not a read value. `diziet` is weaker evidence for the same inference: it had already been off since 2026-08-21 for unrelated, undiagnosed reasons (see the open question above), so unlike the other two hosts its state immediately before the outage was never verified as healthy. An already-off machine should still power on at AC restore under a "Power On" policy, so `diziet`'s failure to come back is still consistent with the same non-"power on" policy — it just isn't independent confirmation of it the way `empiricist` and `zoologist` are.

Because this is a per-host firmware setting with no OS-level visibility and no remote path, it must be checked and corrected **physically, per host**, and it is exactly the kind of setting the "host configuration must be identical" consequence at the top of this doc is warning about — a fleet where three otherwise-identical Linux builders can silently diverge on outage behavior, discoverable only by an actual outage.

Menu paths (differ by vendor — do not assume the NUC path applies to the Beelink):

- **NUC (`diziet`, `zoologist`)**: press `F2` at power-on to enter setup → **Power → Secondary Power Settings → "After Power Failure"** → set to **Power On** → `F10` to save and exit.
- **Beelink SER (`empiricist`)**: press `Del` or `F7` at power-on → the option is named **"Restore AC Power Loss"** or **"State After G3"**, and depending on SER generation lives under either _Chipset → PCH/SoC Power Management_ or _Advanced → ACPI Settings_ → set to **Power On** / **S0 State**. This menu path is genuinely different from the NUC's and must not be assumed identical when someone is next in front of these machines.

**Why "Power On" and not "Last State":** "Last State" resumes whatever power state the machine was in immediately before the outage. That is wrong for an unattended CI builder specifically because it means any _deliberate_ shutdown (a manual power-off for maintenance, a firmware update, moving the box) leaves the machine off after the next outage too — the two failure modes compound instead of the AC-restore policy being a clean, single fallback. "Power On" always brings the machine back regardless of why it was off.

### No BMC exists on any host

None of these three hosts has a baseboard management controller, and none of the product lines involved (Intel NUC11, Beelink SER) ships one. This is recorded here so it is not re-derived during the next incident:

- `ipmitool` is not installed on any of the three hosts.
- `/dev/ipmi*` does not exist on any of the three.
- `/sys/class/ipmi` does not exist on any of the three.

There is consequently no remote console and no remote power-on path for any of these machines — physical presence is the only way to power one on or to read/change the AC-restore setting.

Two things that look like they might substitute for a BMC read, and don't:

- **`dmidecode` cannot answer this, even with root.** SMBIOS type 3 (System Enclosure) exposes `Boot-up State` and `Power Supply State` fields, but neither of those is the AC-restore policy — they describe enclosure/PSU status fields, not what the firmware does after an AC loss.
- **The UEFI setup variables under `/sys/firmware/efi/efivars`** (`Setup-80e1202e-…`, `PchSetup-…`, `SaSetup-…`, `AmiWrapperSetup-…`, `AMD_PBS_SETUP-…`) are vendor-private opaque binary blobs. There is no supported, documented way to decode the AC-restore bit out of them.

### Why the macOS agents recovered and the Linux agents did not

`.buildkite/README.md` already documents `bazel-any` as one heterogeneous queue spanning Mac and Linux agents (see the top of this doc); this is the specific mechanism behind the outage-recovery gap between the two halves of that queue.

**macOS (`anaplian`, `skaffen` — both `Mac16,10` Mac mini M4):**

- `pmset autorestart = 1`, `pmset sleep = 0` — the firmware/OS auto-restarts on AC restore and never sleeps.
- FileVault is **off** — no disk-unlock prompt blocks boot.
- Auto-login is enabled (`autoLoginUser = brianduff`, `/etc/kcpassword` present) — the console reaches a logged-in GUI session with no human input.
- The Buildkite agents are **user LaunchAgents** — `~/Library/LaunchAgents/homebrew.mxcl.buildkite-agent@3.plist` and `…@3-bazel-any.plist`, both `RunAtLoad=true` with `KeepAlive{SuccessfulExit=false}` — loaded in the GUI launchd domain of that logged-in user session. There are **no** buildkite LaunchDaemons on these hosts.

The macOS recovery chain is therefore login-dependent end to end: `autorestart` → boot → no FileVault prompt → auto-login → GUI-domain LaunchAgents load once a user session exists.

**Linux (`diziet`, `zoologist`, `empiricist`):** firmware AC-restore policy → boot → `buildkite-agent.service`, a **system** unit that needs no login session at all (see "Verified-good Linux boot chain" below).

**This is a deliberate difference, not a gap to close.** The Linux side does not require auto-login today and should not grow one — a system unit with no session dependency is a strictly simpler and more robust recovery path than the macOS LaunchAgent-in-a-GUI-session chain, and the fix for the Linux hosts not recovering is the firmware AC-restore setting above, not mimicking the macOS auto-login mechanism.

### Verified-good Linux boot chain

Confirmed identically on all three hosts as of the 2026-09-02 recovery, so it does not need to be re-derived during the next incident:

- `buildkite-agent.service` is `enabled` (`WantedBy=multi-user.target`) and `active (running)`. It is the plain unit described earlier in this doc, not the `@.service` template, and runs as `User=buildkite-agent`.
- No login session is required to start it: there are no user-scoped systemd units for the `buildkite-agent` account (`/var/lib/buildkite-agent/.config/systemd/user` does not exist), and uid 997 (`buildkite-agent`) is correctly **not** set to linger.
- It starts fast and unattended: on `diziet`, `journalctl` records its boot-log start at 19:09:52 and `Started buildkite-agent.service` at 19:10:00 — 8 seconds after the kernel starts logging, not 8 seconds after power-on. (`journalctl`'s boot timeline begins at kernel start, so it excludes the 25.8s firmware and 2.3s loader phases in the `systemd-analyze` breakdown below — those happen before the kernel, and thus before `journalctl`, is even running.) That 8-second figure is comfortably inside the 47.8s total boot time, i.e. the agent is up well before userspace finishes settling, with nobody logged in.
- `/mnt/ssd` (the Bazel-cache disk described in "Disk layout" above) carries `nofail` in `/etc/fstab` on all three hosts (`… /mnt/ssd ext4 defaults,nofail 0 2`). This is the specific thing that prevents a missing or slow-to-appear cache disk from dropping the boot into an emergency shell that would otherwise wait forever for interactive input that never comes on an unattended builder.
- No failed units at boot, no full-disk encryption, no boot passphrase, and Ubuntu is first in `BootOrder` on all three. Secure Boot is enabled on `diziet` and `zoologist`, disabled on `empiricist`.
- `systemd-analyze` for that boot: `diziet` — `25.835s (firmware) + 2.263s (loader) + 1.208s (kernel) + 1.580s (initrd) + 16.937s (userspace) = 47.825s`; `zoologist` — `41.561s` total.

### Recovery checklist

How to tell "the host did not power back on" apart from "it powered on but the agent failed to start," without physical access to the host:

1. `tailscale status` — a host that's up and networked shows as online; a host that's still powered off does not.
2. If it's offline, it did not power back on — Tailscale needs a running OS to phone home, so there is no in-band way to reach a powered-off host. The only remedy is physical access: press the power button, or wait for the next scheduled physical check.
3. Once the host is online (whether that's because it was already up, or because you just powered it on physically), run `journalctl --list-boots` and compare the most recent boot's start time against when you expect it to have come back (e.g. against a known AC-restore time), to confirm the outage gap. **`last` is not installed on any of the three hosts — do not reach for it.** `journalctl --list-boots` is the tool that actually works here.
4. If the host is up but the agent isn't registered in `bk agent list`, check `systemctl status buildkite-agent.service` and the unit's journal (`journalctl -u buildkite-agent.service`) for why it failed to start, rather than assuming a power problem.
5. Anything requiring `sudo` needs a human physically or interactively present: all three hosts prompt for a password for the `bduff` account, and there is **no passwordless sudo** on any of them (consistent with the note at the top of this doc).

## Needs operator input

The following could not be verified without root, and are **not** guessed at above — if you need them, run these as an operator with sudo on the relevant host:

- **Full `buildkite-agent.cfg` contents** (tags beyond what's visible via `bk agent list`, the `spawn` setting believed to explain `empiricist`'s two agents from one process, hooks-path overrides, etc.): `sudo cat /etc/buildkite-agent/buildkite-agent.cfg`
- **The `buildkite-agent` user's SSH/deploy-key material** (to directly confirm which credential mechanism Linux agents push with, as described in "Deploy-key posture", rather than relying solely on `.buildkite/README.md`'s observed-behavior evidence): `sudo ls -la /var/lib/buildkite-agent/.ssh/` and `sudo cat /var/lib/buildkite-agent/.ssh/config` (if present).
- **Confirming which config mechanism produces two agent registrations from one `empiricist` process** (spawn count in the cfg file vs. some other mechanism): `sudo grep -i spawn /etc/buildkite-agent/buildkite-agent.cfg`
- **Reading, and if needed setting, the firmware AC-restore policy on all three hosts** (see "The firmware AC-restore policy is a fleet invariant" above) — this requires physical presence at each machine's BIOS setup menu; there is no OS-level or remote read/write path. Use the per-vendor menu paths documented there: NUC (`diziet`, `zoologist`) via `F2` at power-on → Power → Secondary Power Settings → "After Power Failure"; Beelink SER (`empiricist`) via `Del`/`F7` at power-on → "Restore AC Power Loss" / "State After G3". Set all three to **Power On**.
- **Optionally, updating `diziet`'s BIOS to match `zoologist`'s** (see "Known inconsistency: BIOS version drift" above) — also requires physical presence; this closes the firmware-version gap between the two otherwise-identical NUC11PABi5 boards but is not required to fix the AC-restore behavior itself.
