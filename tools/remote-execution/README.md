# Remote execution: the NativeLink hub and the macOS workers

This directory holds everything that is installed on the hosts that run mono's remote builds on macOS workers: the NativeLink configs, the units that start them, the pinned fork build recipe, the hub's health check, the hub's restart and CAS exporters, and this runbook. Grafana dashboards and `prometheus/prometheus.yml` are published by Buildkite ([grafana/README.md](grafana/README.md), [prometheus/README.md](prometheus/README.md)). To screenshot a dashboard change, run `//tools/remote-execution/grafana:capture` ([usage](grafana/README.md#capturing-screenshots)). [Worker releases](nativelink/release/README.md) build and sign versioned binaries and roll out the declared host configs through an approval gate. The release inventory includes the additional Macs gravitas and killingtime and preserves the observed Linux capacity; the historical tables below document their inspection dates. Hub and monitoring helper installation remains described below. A change to how the scheduler behaves is a reviewed change, and `tests/config_test.sh` keeps the files consistent with each other. Copying a hub file whose content already matches the host is a no-op ("Installing or updating hub files").

What decides whether a build executes remotely is elsewhere: [`.buildkite/README.md`](../../.buildkite/README.md) for CI steps and [`tools/test-sandbox/README.md`](../test-sandbox/README.md) for a developer's Mac. The hub schedules the Linux workers too ("Routing" below). Interactive worker bring-up (macOS, local Linux, and Azure Spot Linux workers) lives in [`runbooks/ci-worker-runbook.md`](runbooks/ci-worker-runbook.md) (`bazel run //tools/remote-execution/runbooks:serve`). Most Linux worker configs and units are installed per host and described in [`.buildkite/linux-agents-runbook.md`](../../.buildkite/linux-agents-runbook.md), "Remote execution workers". The exceptions kept here are `nativelink/headcrash-worker/` and the sandbox sync/status files listed in the table below.

## What is here

| File                                                                                                                                     | Installed as                                                              | What it is                                                                                                                                                                                                                                                           |
| ---------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nativelink/hub.json5`                                                                                                                   | `~/nativelink-macos-hub/hub.json5` on the hub                             | Scheduler, CAS and action cache. Every scheduler timeout, with its reason.                                                                                                                                                                                           |
| `nativelink/nativelink-macos-hub.service`                                                                                                | `/etc/systemd/system/` on the hub (root)                                  | Starts the hub, as a system unit (`User=bduff`).                                                                                                                                                                                                                     |
| `nativelink/hub-health.sh`                                                                                                               | `~/nativelink-macos-hub/hub-health.sh` on the hub                         | The health check.                                                                                                                                                                                                                                                    |
| `nativelink/nativelink-macos-hub-health.{service,timer}`                                                                                 | `~/.config/systemd/user/` on the hub                                      | Runs the health check every minute.                                                                                                                                                                                                                                  |
| `nativelink/hub-textfile-metrics.sh`                                                                                                     | `~/nativelink-macos-hub/hub-textfile-metrics.sh`                          | Hub restart state and cgroup memory for node_exporter's textfile collector.                                                                                                                                                                                          |
| `nativelink/nativelink-hub-textfile.{service,timer}`                                                                                     | `/etc/systemd/system/` on the hub (root)                                  | Runs the restart exporter every 30 s.                                                                                                                                                                                                                                |
| `nativelink/worker-slots-exporter.py`                                                                                                    | `~/nativelink-macos-hub/worker-slots-exporter.py`                         | Per-worker slots, connected worker count, loopback `/status` probe, hub journal fault counters, and CAS eviction figures, on 127.0.0.1:9108.                                                                                                                         |
| `nativelink/worker_identity.py`                                                                                                          | `~/nativelink-macos-hub/worker_identity.py`                               | Shared worker-id parser and per-worker static/ephemeral classifier used by the exporter, hub-health, and hub install.                                                                                                                                                |
| `nativelink/nativelink-worker-slots-exporter.service`                                                                                    | `~/.config/systemd/user/` on the hub                                      | Starts the slots, health and CAS exporter.                                                                                                                                                                                                                           |
| `grafana/dashboards/nativelink-overview.json`                                                                                            | `/etc/grafana/nativelink-dashboards/` (Buildkite)                         | NativeLink Overview Grafana dashboard. Published by Buildkite; see [grafana/README.md](grafana/README.md).                                                                                                                                                           |
| `grafana/dashboards/nativelink-workers.json`                                                                                             | `/etc/grafana/nativelink-dashboards/` (Buildkite)                         | NativeLink Workers dashboard. Published by Buildkite; see [grafana/README.md](grafana/README.md).                                                                                                                                                                    |
| `grafana/dashboards/buildkite-pipelines.json`                                                                                            | `/etc/grafana/nativelink-dashboards/` (Buildkite)                         | Buildkite pipelines dashboard. Published by Buildkite; see [grafana/README.md](grafana/README.md).                                                                                                                                                                   |
| `grafana/provisioning/nativelink.yaml`                                                                                                   | `/etc/grafana/provisioning/dashboards/` (Buildkite)                       | File dashboard provider scoped to `/etc/grafana/nativelink-dashboards/`. Published by Buildkite; see [grafana/README.md](grafana/README.md).                                                                                                                         |
| `prometheus/prometheus.yml`                                                                                                              | `/etc/prometheus/prometheus.yml` (Buildkite)                              | Prometheus scrape jobs for the hub, workers, Mac volume probes, and fseventsd. Published by Buildkite; see [prometheus/README.md](prometheus/README.md).                                                                                                             |
| `grafana/alerting/nativelink-hub.yaml`                                                                                                   | `/etc/grafana/provisioning/alerting/` on the hub (root)                   | Grafana Unified Alerting rules for store health timeouts, `/status`, connected workers, timeouts/kills, decoded-size errors, store ENOSPC write failures, ext4 directory-index-full warnings, `/mnt/cache` fullness, hub restart loops, and monitoring availability. |
| `fseventsd/fseventsd_exporter.py`                                                                                                        | `~/.local/lib/fseventsd-monitor/` on each Mac                             | fseventsd's memory footprint, restarts, watchdog state (`fseventsd_watchdog_up` always emitted) and file-event volume by path prefix, on port 9112 ("fseventsd monitoring").                                                                                         |
| `fseventsd/install-fseventsd-monitor.py`                                                                                                 | run on each Mac via `sudo` (once per host; `--check` any time)            | Normal Mac fseventsd setup/upgrade/check path: under `sudo` installs both root `com.brianduff.fseventsd-watchdog` and user `com.brianduff.fseventsd-monitor`; unprivileged or `--check` fails loudly if the watchdog is missing, drifted, or stale.                  |
| `fseventsd/fseventsd_clients.py`                                                                                                         | `/usr/local/libexec/fseventsd-monitor/` on each Mac (root)                | Root-only: which processes have Mach connections to fseventsd (the holders of event streams).                                                                                                                                                                        |
| `fseventsd/com.brianduff.fseventsd-clients.plist`                                                                                        | `/Library/LaunchDaemons/` on each Mac (root)                              | Root-only: runs `fseventsd_clients.py` every five minutes.                                                                                                                                                                                                           |
| `fseventsd/fseventsd_watchdog.py`                                                                                                        | `/usr/local/libexec/fseventsd-monitor/` on each Mac (root)                | Root-only: threshold-based, hysteresis/rate-limited watchdog that reads XNU physical footprint (`proc_pid_rusage`, `top` fallback) and restarts `fseventsd` above 512 MiB (clearing at 384 MiB).                                                                     |
| `fseventsd/install-fseventsd-watchdog.py`                                                                                                | called by `install-fseventsd-monitor.py` under `sudo`                     | Root-only LaunchDaemon installer helper for `com.brianduff.fseventsd-watchdog` (also usable standalone via `sudo`).                                                                                                                                                  |
| `grafana/dashboards/mac-fseventsd.json`                                                                                                  | `/etc/grafana/nativelink-dashboards/` (Buildkite)                         | Mac fseventsd dashboard: footprint, restarts, watchdog health/activity and event rate by path prefix, per host. Published by Buildkite; see [grafana/README.md](grafana/README.md).                                                                                  |
| `grafana/dashboards/repositories.json`                                                                                                   | `/etc/grafana/nativelink-dashboards/` (Buildkite, after helper reinstall) | Code lines over time per repository. Needs the tiny Prometheus and datasource in [repo-metrics/README.md](repo-metrics/README.md).                                                                                                                                   |
| `repo-metrics/`                                                                                                                          | `~/repo-metrics` and `~/.config/systemd/user/` (manual)                   | Daily code-line collector, tiny 10-year Prometheus on `127.0.0.1:9091`, and backfill. Merging installs nothing; see [repo-metrics/README.md](repo-metrics/README.md).                                                                                                |
| `grafana/alerting/mac-fseventsd.yaml`                                                                                                    | `/etc/grafana/provisioning/alerting/` on the hub (root)                   | Alert rules for the start of an fseventsd runaway, a footprint above an eighth of RAM, the exporter going missing, the watchdog missing/stale, and watchdog rate-limit suppressions or failures.                                                                     |
| `grafana/preview-fseventsd-alerts.py`                                                                                                    | run on the hub                                                            | Previews those five rules against Grafana's evaluator with synthetic series.                                                                                                                                                                                         |
| `nativelink/volume_probe.py`, `nativelink/volume_exporter.py`, `nativelink/volume_agent_hook.py`                                         | `~/.local/lib/nativelink-volume/` on each Mac                             | Bounded volume probe, its launchd exporter, and the Buildkite pre-checkout/pre-command hook ("Mac worker volume stalls").                                                                                                                                            |
| `nativelink/install-volume-probe.py`                                                                                                     | run on each Mac                                                           | Installs the volume probe files, launchd job and agent hooks.                                                                                                                                                                                                        |
| `nativelink/volume-scrape-config.py`                                                                                                     | local review helper                                                       | Prepares a Prometheus scrape job from the `node` job's Mac targets for a PR. Add the job to `prometheus/prometheus.yml` and merge; do not install the result onto headcrash.                                                                                         |
| `grafana/alerting/nativelink-volumes.yaml`                                                                                               | `/etc/grafana/provisioning/alerting/` on the hub (root)                   | Alert rules for Mac volume stalls, persistent errors, disk headroom and unavailable volume/disk monitoring.                                                                                                                                                          |
| `grafana/preview-volume-alerts.py`                                                                                                       | run on the hub (Grafana host)                                             | Previews the volume alert rules against synthetic series.                                                                                                                                                                                                            |
| `grafana/alert_preview.py`                                                                                                               | beside the `preview-*.py` scripts                                         | Shared Grafana `/api/v1/eval` client imported by every `preview-*.py`; keep it beside them.                                                                                                                                                                          |
| `nativelink/worker-macos.json5`                                                                                                          | `~/nativelink/worker-macos.json5` on each Mac                             | The worker. The same file on every Mac.                                                                                                                                                                                                                              |
| `nativelink/com.brianduff.nativelink.plist`                                                                                              | `~/Library/LaunchAgents/` on each Mac                                     | Starts the worker and sets what differs per Mac.                                                                                                                                                                                                                     |
| `nativelink/action-env.sh`                                                                                                               | `~/nativelink/action-env.sh` on each Mac                                  | Wraps every action: picks the Xcode and SDK the action asks for.                                                                                                                                                                                                     |
| `nativelink/headcrash-worker/`                                                                                                           | `~/nativelink/` and `~/.config/systemd/user/` on `headcrash`              | The Linux worker on the hub's host: `worker.json5`, its user unit and the `memory.conf` and `60-v1.8.conf` drop-ins. Other Linux workers differ (see the Linux runbook).                                                                                             |
| `nativelink/build-worker.sh`                                                                                                             | run on one Mac, and on the Linux hosts that need a binary                 | Builds the worker binary, or with `--role hub` runs the hub test suite and fixture copy, from the pinned `spinyfin/nativelink` fork commit.                                                                                                                          |
| `nativelink/verify-launchdaemon-network.py`                                                                                              | run on one Mac via `--print-ssh-command <mac>` (interactive sudo)         | throwaway three-way Local Network probe; touches no production job.                                                                                                                                                                                                  |
| `nativelink/sandbox-sync.py`, `nativelink/sandbox-status.py`                                                                             | `~/nativelink/` on each Linux worker                                      | [Automatic sandbox sync and live drift reporting](../../.buildkite/linux-agents-runbook.md#automatic-linux-sandbox-sync-and-drift-reporting).                                                                                                                        |
| `nativelink/nativelink-sandbox-sync.service`, `nativelink/nativelink-sandbox-sync.timer`, `nativelink/nativelink-sandbox-status.service` | `~/.config/systemd/user/` on each Linux worker                            | [Sandbox sync timer and status service installation](../../.buildkite/linux-agents-runbook.md#automatic-linux-sandbox-sync-and-drift-reporting).                                                                                                                     |

## Hosts

The hub is a Linux host with the stores on an internal disk. It runs no actions. Its listen addresses, data directory, store caps, expected worker count, and any optional `NL_HEALTH_*` overrides are declared in [`nativelink/release/hub.json`](nativelink/release/hub.json), which renders `~/nativelink-macos-hub/hub.env` for the [gated hub rollout](nativelink/release/README.md#hub-config-rendered-from-the-repo); `hub.json5` lists the expanded variables. The formerly documented `NL_HUB_CAS_MAX_BYTES` was 3734977866444 bytes (95% of the filesystem minus 5 GB AC). The size-partitioned CAS reserves 300 GB for small blobs, sets `NL_HUB_CAS_LARGE_MAX_BYTES` to 3.4 TB, and grows AC to 20 GB; `hub_install.py preflight` verifies the live disk budget (accounting for declared one-time `data_retirements` in `hub.json`) before stopping the hub. See the [disk preflight](nativelink/release/README.md#headcrash-disk-preflight).

Inventory slots, content caps and `NL_WORKER_DATA` paths below come from `nativelink/release/hosts.json`. Hardware and capacity figures were reconciled across all eight Mac workers on 2026-12-29. Use these values for new installations. Capacity and data-path updates in `hosts.json` roll out through the worker release pipeline (staged via `canary_hosts` when configured).

| Mac           | Model    | Cores | RAM   | Slots | `NL_WORKER_STORE_MAX_BYTES` | Internal container (GB / GiB) | `/Volumes/ssd`                                    | External `/Volumes/build-storage` | `NL_WORKER_DATA`                         |
| ------------- | -------- | ----- | ----- | ----- | --------------------------- | ----------------------------- | ------------------------------------------------- | --------------------------------- | ---------------------------------------- |
| `anaplian`    | Mac16,10 | 10    | 16 GB | 12    | 40000000000                 | 494.4 / 460                   | 4.0 TB external USB APFS SSD                      | none                              | `/Users/brianduff/nativelink/v1.8`       |
| `skaffen`     | Mac16,10 | 10    | 16 GB | 12    | 40000000000                 | 494.4 / 460                   | 4.0 TB external USB APFS SSD                      | none                              | `/Users/brianduff/nativelink/v1.8`       |
| `arbitrary`   | Mac18,5  | 12    | 16 GB | 10    | 40000000000                 | 245.1 / 228                   | 40 GB quota APFS volume **in internal container** | 2.0 TB external PCIe APFS SSD     | `/Volumes/build-storage/nativelink/v1.8` |
| `determinist` | Mac18,5  | 12    | 16 GB | 12    | 40000000000                 | 245.1 / 228                   | 40 GB quota APFS volume **in internal container** | 2.0 TB external PCIe APFS SSD     | `/Volumes/build-storage/nativelink/v1.8` |
| `rascal`      | Mac18,5  | 12    | 16 GB | 10    | 40000000000                 | 245.1 / 228                   | 40 GB quota APFS volume **in internal container** | 2.0 TB external PCIe APFS SSD     | `/Volumes/build-storage/nativelink/v1.8` |
| `zakalwe`     | Mac16,10 | 10    | 16 GB | 12    | 25000000000                 | 245.1 / 228                   | 2.0 TB external PCIe APFS SSD                     | none                              | `/Users/brianduff/nativelink-data/v1.8`  |
| `gravitas`    | Mac17,14 | 18    | 64 GB | 28    | 40000000000                 | 994.6 / 926                   | 250 GB quota APFS volume in internal container    | none                              | `/Users/brianduff/nativelink/v1.8`       |
| `killingtime` | Mac17,14 | 18    | 64 GB | 28    | 40000000000                 | 994.6 / 926                   | 250 GB quota APFS volume in internal container    | none                              | `/Users/brianduff/nativelink/v1.8`       |

The [macOS remote-execution investigation](../../docs/investigations/nativelink-macos-remote-execution.md) measured about four concurrent Rust compiles as RAM-safe on a 16 GB host. Memory pressure should therefore be expected on the 16 GB workers; the scheduler’s `worker_timeout_s` allows for pauses under that pressure before evicting a silent worker. This is background for the timeout policy; retain the inventory slot counts above.

`/Volumes/ssd` means different physical storage on different Mac classes: on `anaplian`, `skaffen`, and `zakalwe` it is a dedicated external APFS SSD, whereas on `arbitrary`, `determinist`, and `rascal` (and on the 994.6 GB Mac Studios `gravitas` and `killingtime`) it is an APFS sibling volume inside the internal container. Anything written to `/Volumes/ssd` on the three M6 minis consumes their 245.1 GB internal container. Those three minis instead carry a 2.0 TB external case-insensitive APFS SSD at `/Volumes/build-storage`, which holds the Darwin CI output bases (`/private/var/tmp/bazel_darwin_ci_output_base` -> `/Volumes/build-storage/ci-output-bases`), `mono`'s CI repobin cache (`/Volumes/build-storage/repobin-cache`), and the NativeLink worker's store and work directories (`/Volumes/build-storage/nativelink/v1.8`). `install.py` refuses to deploy or start a Mac worker on `/Volumes/...` unless the volume is mounted on an APFS container distinct from `/System/Volumes/Data`, formatted case-insensitive APFS, and writable by the worker user.

`zakalwe` runs with `NL_WORKER_DATA=$HOME/nativelink-data/v1.8` on the internal data volume while its CI output bases and `~/Library/Caches` live on its external 2.0 TB `/Volumes/ssd`. Use the [signed-worker install and SSD migration runbook](nativelink/macos-worker-signing.md) and [`runbooks/ci-worker-runbook.md` N12](runbooks/ci-worker-runbook.md) for external-disk grants, verification, and cleanup; historical external-disk stalls still warrant the volume monitoring below.
All eight macOS workers are scraped by Prometheus in `node`, `nativelink-volume`, and `fseventsd`.

The Linux workers are the hosts in [`.buildkite/linux-agents-runbook.md`](../../.buildkite/linux-agents-runbook.md), "Remote execution workers".

### Disk budgets to install

NativeLink 1.8.6's filesystem `max_bytes` counts `store/content`. On these Macs `std::fs::copy` creates APFS clones for `store/content.exec`; action executables are cloned too. Rascal's executable variants measured 39.85 GB of allocated blocks but **zero private bytes** on 2026-12-06. Adding their `du` size to content or work double-counts shared blocks. There is no evidence for an 80 GB physical store. Preserve the current content caps; reserve temporary writes and work separately. See [clone-aware measurements, capacity diagnosis and rollout commands](disk-budget.md).

All amounts below are decimal GB. `worker_disk_budget.py` only enforces the existing content cap, preserving lower limits and all slot settings. `NL_WORKER_STORE_MAX_BYTES` drives content eviction: 40 GB, or 25 GB on zakalwe. Executable variants share blocks; no smaller split cap is installed.

The baseline counts existing internal container allocation once, including system volumes and any internal `/Volumes/ssd` sibling volume, then adds full internal work/temp reserves without crediting drained work. Free headroom is `max(40 GB, 15% of capacity)`, rounded up to 75 GB on the 494.4 GB M4 minis (`anaplian`, `skaffen`) and ~149 GB (15%) on the 994.6 GB Mac Studios (`gravitas`, `killingtime`). When the 2026-12-07 reclamation moved only `/private/var/tmp/bazel_darwin_ci_output_base` to `/Volumes/build-storage` on `arbitrary`, `determinist`, and `rascal`, leaving `NL_WORKER_DATA` internal, growth in non-`mono` Buildkite output bases (`~/Library/Caches/bazel`, 14.8–22.3 GB), `~/.cache/repobin` (8.8–11.3 GB), and the internal `/Volumes/ssd` quota volume (25.1–25.8 GB) consumed the thin margin; on 2026-12-29 `arbitrary` fell to 0.12 GB free with all slots busy and 12 GB in `work` (`No space left` in 18 worker log lines). Moving `NL_WORKER_DATA` (`store` and `work`) to `/Volumes/build-storage/nativelink/v1.8` removes both the ~35–40 GB physical CAS store (after owner cleanup of `~/nativelink/v1.8`) and the entire 4 GB store-temp + 20–24 GB active-work reserve from the internal container onto the 2.0 TB external drive (~1.92–1.94 TB free before migration):

| Host          | Slots | Content cap | `NL_WORKER_DATA` disk               | Internal capacity | Internal baseline after old-store cleanup  | Internal store temp reserve | Internal work reserve | Internal free target | Expected internal margin |
| ------------- | ----- | ----------- | ----------------------------------- | ----------------- | ------------------------------------------ | --------------------------- | --------------------- | -------------------- | ------------------------ |
| `anaplian`    | 12    | 40          | internal (`494.4 GB`)               | 494.4             | 310.7                                      | 4                           | 24                    | 75                   | +80.7                    |
| `skaffen`     | 12    | 40          | internal (`494.4 GB`)               | 494.4             | 343.1                                      | 4                           | 24                    | 75                   | +48.3                    |
| `arbitrary`   | 10    | 40          | external `/Volumes/build-storage`   | 245.1             | ~182.1 (or ~171.6 after `repobin` cleanup) | 0 (4 on external 2.0 TB)    | 0 (20–24 external)    | 40                   | +23.0 (+33.5 w/ repobin) |
| `determinist` | 12    | 40          | external `/Volumes/build-storage`   | 245.1             | ~166.7 (or ~157.9 after `repobin` cleanup) | 0 (4 on external 2.0 TB)    | 0 (24 external)       | 40                   | +38.4 (+47.2 w/ repobin) |
| `rascal`      | 10    | 40          | external `/Volumes/build-storage`   | 245.1             | ~143.5 (or ~132.2 after `repobin` cleanup) | 0 (4 on external 2.0 TB)    | 0 (20 external)       | 40                   | +61.6 (+72.9 w/ repobin) |
| `zakalwe`     | 12    | 25          | internal (`~/nativelink-data/v1.8`) | 245.1             | 173.7 (after output-base/Caches move)      | 4                           | 24                    | 40                   | +3.4                     |
| `gravitas`    | 28    | 40          | internal (`994.6 GB`)               | 994.6             | ~311.5                                     | 4                           | 56                    | 149.2                | +473.9                   |
| `killingtime` | 28    | 40          | internal (`994.6 GB`)               | 994.6             | ~317.8                                     | 4                           | 56                    | 149.2                | +467.6                   |

Because `store/tmp` (4 GB) and `work` (2 GB/slot: 20 GB at 10 slots, **24 GB at 12 slots on both `arbitrary` and `determinist`**) now execute on `/Volumes/build-storage` (68 GB total worker budget out of ~1.92 TB free externally), busy worker slots no longer draw down `/System/Volumes/Data` on the three M6 minis: raising `arbitrary` to 12 slots alongside `determinist` leaves the internal container free space unchanged at ~63–73 GB (>40 GB free with all 12 slots busy). See [`disk-budget.md`](disk-budget.md) for the 2026-12-29 per-host consumer breakdown and exact owner migration commands.

Work reserves 2 GB per slot, rounded above rascal's observed 16 GB / ten-action `du` snapshot (1.6 GB/action). This is conservative for shared inputs: a later clone-aware work sample had 6.22 GB allocated but only 0.046 GB private. Newly written outputs still need real space. The four Buildkite job slots share the output-base and cache allowances; they do not each get the whole allowance. Private-block measurements found output bases at 20.2–24.7 GB on the small Macs and 54.6 GB on skaffen, with caches at 15.3–17.8 GB on the small Macs, 31.3 GB on zakalwe and 62.7–66.5 GB on the large Macs. Rascal also has 17.1 GB on `/Volumes/ssd` in the same internal APFS container; that is included in the observed baseline too. The large Macs' `/Volumes/ssd` volumes are on separate 4 TB containers and do not consume internal headroom.

These are conservative planning reserves, not filesystem quotas. The clone-aware inventory and `df` table in the runbook are the observed values. The four small Macs need more room to carry the full additional reserves; zakalwe is already critically full: it has about 0.12 GB free, 17.2 GB of VM allocation and 202.6 GB on Data. Preserve its lower cap and restore container headroom before resuming work. NativeLink eviction does not manage Bazel output bases, caches, swap, simulator images or old build trees. No periodic wipe is installed. Measure normal four-job builds at the existing worker slot counts; investigate disk consumers and restore headroom without lowering worker slots, Buildkite workers, Bazel jobs or local resources.

The existing node_exporter supplies a Grafana warning when an APFS data/cache volume has **less than 15% available, or less than 40 GB on `/System/Volumes/Data` and `/Volumes/build-storage` when those volumes report more than 100 GB, for one minute**. It checks the internal data volume and `/Volumes/*`, including cache volumes with quotas, and excludes tiny APFS system helper volumes. A separate alert detects missing node_exporter/data-volume metrics. **Free headroom is separate from every allocated component**, including work and temporary writes. After resolving the shortfalls, fully consuming the additional work/temp reserves on the small hosts leaves 40 GB free at the alert boundary; an overrun consumes that reserve and triggers the alert. Cache volumes such as `/Volumes/ssd` use only the 15% threshold, including a 40 GB or 40 GiB quota: 23 GB available is healthy. The internal Data volume and `/Volumes/build-storage` keep both thresholds. The 100 GB size gate sits well above the quota so GiB rounding cannot enroll `/Volumes/ssd` in the absolute arm. The rules are in `grafana/alerting/nativelink-volumes.yaml`; the [rollout](disk-budget.md) installs them without changing the existing receiver. Alerts are visible in Grafana; its current `empty` receiver sends no external notifications.

## Mac worker volume stalls

A removable-volume privacy prompt can block filesystem calls in the kernel, including NativeLink uploads and Bazel's repository cache, while the host still answers SSH. Full Disk Access has not reliably prevented this. Look for **NativeLink Mac worker volume stalled** in Grafana and the **Volume response age** panel repeated per host in NativeLink Workers. The alert includes the host and path. **NativeLink Mac volume monitoring unavailable** means the probe cannot be trusted; Buildkite also fails closed when the probe is unavailable.

`nativelink/volume_exporter.py` runs as `com.brianduff.nativelink-volume` on each Mac. Every ten seconds it starts concurrent `stat` children for the configured worker directory, cache directories, and their external volume roots. Each child has a two-second deadline. A timed-out child receives SIGKILL, but the supervisor never waits for its death: a kernel-blocked child is retained and polled, without spawning replacements until it exits. The HTTP server serves the last completed snapshot without touching those volumes. All probe code, configuration, working directories and logs reside on the internal disk. No NativeLink settings or timeouts are changed.

The probe exposes `nativelink_volume_up`, `nativelink_volume_seconds_since_success`, `nativelink_volume_seconds_since_response`, `nativelink_volume_probe_error`, `nativelink_volume_last_success_timestamp_seconds`, `nativelink_volume_probe_duration_seconds` and `nativelink_volume_last_check_timestamp_seconds`. A path that has never succeeded ages from probe startup, while its last-success timestamp remains zero. The stall alert fires on `seconds_since_response`: the time since a path last answered at all, so a quick failure such as a deleted cache directory (reported by `probe_error`) is not a stall. The freshness alert also detects a probe loop that stops updating while HTTP still answers.

**Threshold evidence (2026-12-01 UTC).** On anaplian, 100 sweeps of four configured paths (400 samples) measured median 9.1 ms, p99 18.1 ms, maximum 19.0 ms. Another 400 samples requested through the running launchd exporter during CI load measured median 25.5 ms, p99 304.1 ms, maximum 326.9 ms. The two-second child deadline is over six times the loaded maximum. Alerting after 60 seconds without any response allows several ten-second sweeps and 15-second scrapes; Grafana evaluates every 30 seconds. Monitoring loss persists for one minute before firing. Buildkite rejects a job on a stalled (timed-out) sweep immediately, without waiting for the alert threshold. A path that keeps answering quickly with an error is not a stall; **NativeLink Mac volume path failing persistently** (warning) fires when it has also not succeeded for 15 minutes and stays in error for 5 more.

### Install and update

Deployment is manual. Copy `volume_probe.py`, `volume_exporter.py`, `volume_agent_hook.py` and `install-volume-probe.py` from `nativelink/` to a staging directory on the Mac's internal disk, then run the installer as the logged-in Buildkite user:

```sh
/usr/bin/python3 /internal/staging/install-volume-probe.py \
  --worker-plist "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist" \
  --bazelrc /absolute/checkout/mono/.ci.bazelrc \
  --bazelrc /absolute/checkout/another-repo/.ci.bazelrc \
  --listen-address "$TAILSCALE_IPV4"
```

Supply each agent repository's `.ci.bazelrc` (repeat `--bazelrc`); active checkouts are under the `build-path` in `/opt/homebrew/etc/buildkite-agent/*.cfg`. The installer reads `NL_WORKER_DATA` from the existing worker plist, Darwin `--repository_cache` / `--disk_cache` assignments from those `.ci.bazelrc` files, and any external `/Volumes/...` target of `--output_user_root=` in sibling `.ci.darwin.startup.bazelrc` files (or explicit `--startup-bazelrc` arguments). It snapshots the union (including each `/Volumes/<volume>` root) in `~/.local/lib/nativelink-volume/volume-health.json`. Whenever `install.py` deploys or rolls back a Mac worker `NL_WORKER_DATA` change, it automatically updates `volume-health.json`, restarts `com.brianduff.nativelink-volume`, and verifies `POST http://127.0.0.1:9111/check` returns `"ok": true`; rerun `install-volume-probe.py` manually only when `.ci.bazelrc` cache paths change. Runtime probes never read configuration from a potentially stalled checkout. Relative cache paths are rejected. The default hooks directory and agent binary can be overridden with `--hooks-dir` and `--agent-binary`. Integrate any existing pre-checkout/pre-command hook before installing: the installer refuses to overwrite different content.

The installer creates `~/Library/LaunchAgents/com.brianduff.nativelink-volume.plist`, explicitly starts the new probe, verifies a healthy `/check`, then installs executable pre-checkout and pre-command hooks. It only restarts this probe. Test one Mac before installing the others. **Order matters:** deploy the exporters and hooks to every Mac first, and only then update the Grafana alert rules and dashboard on headcrash. The stall rule reads `nativelink_volume_seconds_since_response` with `noDataState: Alerting`, so a rule deployed before the Macs emit that metric alerts for the whole fleet. The initial rollout tested anaplian first, then installed arbitrary, determinist, rascal, skaffen and zakalwe on 2026-12-01 UTC.

The Macs already run node_exporter, scraped over Tailscale. The volume exporter adds port 9111 bound to loopback and the configured Tailscale IPv4, with no new credentials. `/metrics` is read-only; `/check` accepts POST only from loopback. The `nativelink-volume` scrape job lives in `prometheus/prometheus.yml` (Mac targets follow the `node` job). Add a Mac there and merge; Buildkite publishes ([prometheus/README.md](prometheus/README.md)). Do not copy a generated file onto `/etc/prometheus/prometheus.yml`: the next publication overwrites it. `nativelink/volume-scrape-config.py` can still prepare a reviewable job locally from the `node` job's Mac inventory; add the result to `prometheus/prometheus.yml`.

The NativeLink Workers dashboard is published from `grafana/dashboards/nativelink-workers.json` to `/etc/grafana/nativelink-dashboards/` ([grafana/README.md](grafana/README.md)). Copy `grafana/alerting/nativelink-volumes.yaml` to `/etc/grafana/provisioning/alerting/` (root:grafana, 0640). Grafana loads alert provisioning only at startup or through an administrator reload (`POST /api/admin/provisioning/alerting/reload`). Without admin credentials, restart `grafana-server`, which briefly interrupts the UI. Verify `/api/health`, `/api/v1/provisioning/alert-rules`, and `/api/prometheus/grafana/api/v1/rules`. The rules reuse the NativeLink folder, Prometheus datasource and existing `service: nativelink-hub` routing. The existing default receiver is `empty`: alerts appear in Grafana, and no external notification destination is configured.

### Diagnose and recover

On the first stalled (timed-out) sweep of an incident, the exporter captures the previous ten minutes of `com.apple.TCC` unified logs to `~/Library/Logs/nativelink-volume/tcc-<UTC timestamp>.log`. `~/Library/Logs/nativelink-volume/probe.log` prints the exact filename alongside the host and failing paths. Capture runs in another bounded subprocess (ten seconds); a stuck capture cannot stall the probes. Read the capture from the internal disk for the requesting process, attribution chain and grant/denial decision. macOS can redact private fields; an injected stall proves capture and timeout behavior, not that a real privacy prompt will expose every process name.

1. Open the affected Mac's screen and answer the removable-volume privacy prompt for the intended process. A browser remote action can be the requester. Do not repeatedly restart NativeLink or move its data as a recovery shortcut.
2. On that Mac run `curl --max-time 8 -fsS -X POST http://127.0.0.1:9111/check`. Require `"ok": true` and every configured path healthy. Read the saved TCC log before removing the incident evidence.
3. Re-enable each Buildkite label listed in `~/.local/lib/nativelink-volume/volume-health.json`: `launchctl enable "gui/$(id -u)/<label>"`, then `launchctl kickstart "gui/$(id -u)/<label>"` for a stopped service. Do not use `-k` to terminate an agent with an active job. Confirm the agents reconnect in Buildkite and retry the rejected job.

The hook disables agents only on a positive stall report from a fresh sweep: a probe that timed out or is still blocked. Cached timeout rows from a monitor that has stopped sweeping are not a stall. A quick failure (for example a missing cache directory) lets the job run. A probe that cannot be trusted fails the job without disabling anything: an unreachable exporter, a monitor with no fresh sweep or no configured paths, or a probe subprocess that could not be launched. A stall fails the job at once, but agents are disabled only if a second fresh sweep also stalls. If that second check is stale, unavailable, or fails, the job fails and the agents stay enabled. When that happens the hook disables launchd respawn for this host's configured Buildkite services, requests `buildkite-agent stop` for its current agent, and exits 1. Stop is graceful, not `--force`; it permits the job to report failure. Other agents on the host reject their next job through the same hook and disconnect then; jobs already running are not killed. Disabling labels persists until manually re-enabled. If disabling or disconnecting fails, the hook logs that fact and continues rejecting jobs; pause the host's agents manually in Buildkite. Neither hook nor exporter can rescue a job already stuck in a kernel filesystem call before a stall is detected.

### Safe fault injection

For a separate fixture exporter, copy the internal JSON config, choose a different port (for example 19111), an internal fixture log directory and an empty `agent_labels` list. Run `volume_exporter.py <fixture-config> --simulate-stall-path /simulated-stalled-volume`. This substitutes a sleeping subprocess for that additional path; it does not touch the real volume or change the production probe. Injection is refused on the production port or with real agent labels. Temporarily scrape the fixture under a distinct instance in the same Prometheus job to observe the deployed stall rule firing, then remove that target and stop only the fixture exporter. Keep its log capture as evidence.

To exercise hook rejection without stopping a production agent, point the fixture config's `agent_binary` at a recording stub and invoke the unchanged `volume_agent_hook.py` from a diagnostic Buildkite job. A failing exit and the log's host/path/TCC filename demonstrate rejection; the stub is not evidence of a real agent disconnect. Unit tests verify the graceful stop command and launchd disable requests. `grafana/preview-volume-alerts.py <rules-file> http://localhost:3000` also verifies the committed thresholds and missing-monitor branches through Grafana's evaluator without changing provisioning or delivering notifications.

## Routing

One scheduler serves the macOS and the Linux workers, and one CAS and action cache serve both kinds of build. What keeps a macOS action off a Linux worker, and the reverse, is the `OSFamily` platform property:

- **Every worker declares one.** `OSFamily: macos` in `worker-macos.json5`, `OSFamily: linux` in a Linux worker's `worker.json5`.
- **The scheduler matches it exactly** (`OSFamily: "exact"` in `hub.json5`): an action is offered only to workers whose value equals the action's.
- **Every action has one by the time it is scheduled.** Linux builds send `OSFamily=linux` (`ci-remote-linux` in `.ci.bazelrc`). macOS builds send none, and an action without the property would be offered to every worker. The `property_modifier` layer in `hub.json5` therefore gives each arriving action a value: the one its client sent, or `macos` if it sent none.

| The client sends                       | The scheduler sees | Runs on                                                                 |
| -------------------------------------- | ------------------ | ----------------------------------------------------------------------- |
| no `OSFamily`                          | `OSFamily=macos`   | a macOS worker                                                          |
| `OSFamily=macos`                       | `OSFamily=macos`   | a macOS worker                                                          |
| `OSFamily=linux`                       | `OSFamily=linux`   | a Linux worker                                                          |
| `OSFamily=linux`, `worker-host=<name>` | the same           | that Linux worker only                                                  |
| any other `OSFamily`                   | the same           | nothing: it fails after `unsatisfiable_action_timeout_s` (five minutes) |

The default is filled in on the hub, after the client has computed the action's digest. So it changes no cache key, a macOS build needs no flag, and a checkout older than this arrangement routes correctly. `macos` is the default, and not `linux`, because the Linux builds were already tagged and the macOS ones were not.

Measured on 2026-11-22 against a hub with this `hub.json5` and three workers on loopback, one declaring `macos` and two `linux`, eight actions per row: the first four rows of the table ran where it says, and with the `macos` worker stopped an untagged action stayed queued (the hub's queue listing showed it as `OSFamily=macos`) while both `linux` workers sat idle.

**Naming one worker.** Every worker also declares `worker-host` with its own name. A build that adds `--remote_default_exec_properties=worker-host=<name>` runs only on that worker. The hub matches it exactly (`worker-host: "exact"` in `hub.json5`) and refuses to register a worker without one. For a Linux worker the build must also carry `OSFamily=linux`: without it the action is a macOS action and no macOS worker has that name, so it waits and fails.

**Adding a worker.** It must declare `OSFamily` with one of the two values, `worker-host`, `worker_tier=local` and `local_only=1` (the two worker templates declare all four; see [Azure Spot spillover](#azure-spot-spillover)). A worker that declares neither `macos` nor `linux` is never offered anything. A Linux worker must also run every action inside the sandbox the Linux runbook describes, because `ci-remote-linux` sends tests to whatever Linux worker is on this hub.

**A target with its own `exec_properties`** keeps `--remote_default_exec_properties`: Bazel merges the two, and the target's value wins for a name both set. Checked on Bazel 9.3.3 with an execution log: a target setting only `cpu_count=5`, built with `OSFamily=macos`, `cpu_count=1` and `worker-host=<name>` as defaults, ran remotely with `OSFamily=macos`, `cpu_count=5` and `worker-host=<name>`. A Linux build's target therefore stays a Linux action without repeating `OSFamily=linux`.

**When one operating system's workers are all gone** and the other's are connected, that operating system's actions wait, and fail after `unsatisfiable_action_timeout_s`. With no worker connected at all they fail after `no_worker_action_timeout_s`.

### Slots and CPU counts

Every worker declares `cpu_count` equal to `max_inflight_tasks` (its slot count from `nativelink/release/hosts.json`: `worker-macos.json5` expands `${NL_WORKER_SLOTS}` into both, and `release/config.py` substitutes each Linux host's `slots` into both fields of `headcrash-worker/worker.json5`). The scheduler declares `cpu_count: "minimum"`, so NativeLink subtracts an action's `cpu_count` from a worker's available budget while the action is executing and returns it when the action completes, fails, times out, or is killed (evicting a lost worker removes its whole record and a reconnected worker starts at full capacity).

The `property_modifier` layer in `hub.json5` defaults `cpu_count` to `"1"` for every arriving action that does not set one, on both the macOS and Linux pools, using the same move-aside, add, and restore sequence as `OSFamily`:

| The client sends    | The scheduler sees | Capacity taken on the worker                                                     |
| ------------------- | ------------------ | -------------------------------------------------------------------------------- |
| no `cpu_count`      | `cpu_count=1`      | 1 CPU (1 slot); unchanged while no action asks for more than 1                   |
| `cpu_count=N`       | `cpu_count=N`      | `N` CPUs; displaces `N - 1` ordinary 1-CPU actions on the same worker            |
| `cpu_count` > fleet | the same           | nothing: fails with `FAILED_PRECONDITION` after `unsatisfiable_action_timeout_s` |

Like the `OSFamily` default, this rewrite happens in the hub after the client has computed the action digest, so it changes no action cache key. While no action requests more than 1 CPU, the `cpu_count` and `max_inflight_tasks` limits reach zero together on every host in `release/hosts.json`. When an action requests more (for example `cpu_count=4` on a large compile), the default ensures ordinary actions also consume 1 CPU each instead of filling every remaining `max_inflight_tasks` slot beside it.

`hub-health.sh` treats a worker's free capacity as `min(max_inflight_tasks - running_actions, available_platform_properties.cpu_count)` and compares that with the oldest queued action's `cpu_count` from `/demand`. A worker running one 4-CPU action therefore has no free capacity even though three inflight slots are unused, and a 4-CPU action waiting beside 1–3 free CPUs is reported as waiting for CPUs, not as a stuck scheduler. The Grafana **Free slots per worker** panel still uses `nativelink_pool_worker_slots - nativelink_pool_worker_running_actions` (actions, not CPUs), so the same worker looks as if it has three free slots.

**Priority and `max_priority_bypass_s`.** The queue runs the highest `ExecutionPolicy` priority first (Bazel's `--remote_execution_priority`; a higher number runs sooner, the opposite of what the Remote Execution API text says), then the oldest. A higher-priority request that joins an identical queued action raises that action's priority. `max_priority_bypass_s: 240` limits how long an action is passed over: after that it goes ahead of everything that has waited less. Nothing running is stopped. The measured waits behind the value are next to it in `hub.json5`. What CI sends, and the switch that is on by default, are in [`.buildkite/README.md`](../../.buildkite/README.md#remote-execution-priority).

**Multi-CPU starvation and `reservation_hold`.** `hub.json5` enables `reservation_hold` (`hold_after_s: 30`, `max_hold_s: 300`, `max_held_workers: 2`) to prevent multi-CPU actions from waiting indefinitely behind continuous 1-CPU backfill. Once a queued action has waited `hold_after_s` without fitting on any busy worker (and cannot fit after a single running action completes), the scheduler holds the least-busy matching worker and offers it no other work until the large action dispatches, leaves the queue, the worker disconnects/drains, or `max_hold_s` expires. Cost: a held worker stops accepting 1-CPU actions while draining up to `max_hold_s`, withholding up to that worker's slots (worst case 28 slots on macOS or 24 slots on Linux, though only 1–3 CPUs typically sit idle while waiting for running actions to finish). Because `MAIN_SCHEDULER` serves both pools and `max_held_workers` caps holds across the whole scheduler, `max_held_workers: 2` is set so both the macOS and Linux pools can hold a worker simultaneously when both have large actions waiting.

## Reserving CPUs for large Rust compiles: tried and reverted

[mono#5274](https://github.com/spinyfin/mono/pull/5274) set `cpu_count=4` on the compiles of `app_test`, `engine_lib_test`, `runtime` and `runtime_test_support`, to be kept only if total build time improved. It got worse, so it was reverted. Do not retry it unless the Linux pool has spare capacity: with the pool full, four CPUs rarely come free together on one worker.

About 700 `bazel-build-test` jobs, 2026-12-22 to 2026-12-24, Linux medians, before and after:

- `app_test` compile: run time 217 s to 177 s; queue wait 36 s to 113 s.
- `engine_lib_test` compile: 102 s to 98 s, no clear change.
- `runtime_test_support` metadata: queue wait 33 s to 170 s.
- With 150-300 actions queued, reserved compiles waited 178 s against 30 s for ordinary actions. Before, both waited about 40 s.
- Builds that ran these compiles took roughly 3 to 5 minutes longer. The exact size is uncertain: there were only 30 same-day comparison builds, from different hours.

## Azure Spot spillover

`hub.json5` carries `MAIN_SCHEDULER`'s `spot_spillover` block **switched off** (`enabled: false`). While it is off no action is given to a Spot worker, and macOS and Linux actions match the static workers as they did without the block. Nothing here provisions a Spot VM. The field contract is the fork's [`linux_test_spot_spillover.json5`](https://github.com/spinyfin/nativelink/blob/v1.8.6-spinyfin/nativelink-config/examples/linux_test_spot_spillover.json5).

Switched on, the only actions that can overflow to Spot are Linux tests (Bazel's `TestRunner` action with `OSFamily=linux`) that no static Linux worker has room for. The hub decides eligibility itself and discards a client's own claim to it, after the client has computed the action digest, so no cache key changes. Every other action carries `local_only=1`, which only static workers declare.

| Worker property | Static worker (macOS and Linux) | Spot worker                   |
| --------------- | ------------------------------- | ----------------------------- |
| `worker_tier`   | `local`                         | `spot`                        |
| `local_only`    | `1`                             | not declared                  |
| `worker-host`   | its host name                   | a name listed in `spot_hosts` |
| `OSFamily`      | `macos` or `linux`              | `linux`                       |

The hub refuses to register any other combination, whether spillover is on or off. The hub lists `worker_tier`, `local_only` and `worker-host` as `exact`.

**Rollout order: workers, then hub.** A hub without the block accepts the two labels and ignores them; a hub with it refuses a worker that lacks them. Merging rolls the workers automatically, but the hub deploy waits only for its own approval, so `hub_install.py` preflight checks the order: it refuses to deploy a `spot_spillover` hub.json5, leaving the running hub untouched, if a connected worker would be turned away, or, on the first such deploy, if a host in `hosts.json` is not connected and so cannot be checked. Finish the worker rollout (and bring absent hosts back), then retry the hub step. The hub's automatic rollback is safe either way. After the new hub is up, a static worker put back to a config without the labels is refused; roll the hub back first, or roll the worker forward.

**Switching it on or off.**

- **To keep it:** change `enabled` in `hub.json5`, merge, and approve the hub release. A hub restart reads this value.
- **Now, without a restart** (on the hub's host; lost at the next hub restart):

  ```sh
  curl -fsS -X POST http://127.0.0.1:50071/admin/scheduler/MAIN_SCHEDULER/set_spot_spillover/1   # on
  curl -fsS -X POST http://127.0.0.1:50071/admin/scheduler/MAIN_SCHEDULER/set_spot_spillover/0   # off
  ```

  Off stops new dispatches to Spot workers at once.

Do not connect a Spot worker yet. A worker rollout requires the workers connected to the hub to be exactly the hosts in `hosts.json` (`fleet_ready` in [`controller.py`](nativelink/release/controller.py)), so one extra registration, quarantined or not, stops rollouts for the whole fleet.

**Quarantine.** With `quarantine_on_connect: true` every newly connected Spot worker, including a replacement VM under the same name, is quarantined and gets no ordinary work. `GET http://127.0.0.1:50071/admin/scheduler/MAIN_SCHEDULER/workers` shows `"is_quarantined": true` for it (the field is absent otherwise). To check the host, with spillover on, run an eligible test pinned to it (`--remote_default_exec_properties=worker-host=horza` alongside the `ci-remote-linux` flags, with `--nocache_test_results --noremote_accept_cached` so that it executes). Then release it, or put it back:

```sh
curl -fsS -X POST http://127.0.0.1:50071/admin/scheduler/MAIN_SCHEDULER/set_spot_quarantine/horza/0   # release
curl -fsS -X POST http://127.0.0.1:50071/admin/scheduler/MAIN_SCHEDULER/set_spot_quarantine/horza/1   # quarantine
```

A release is not persisted: a reconnect or a hub restart quarantines the host again.

## Version and fork changes

Every host builds from the same pinned [`spinyfin/nativelink`](https://github.com/spinyfin/nativelink) fork commit on `v1.8.6-spinyfin` (`c19612069f4c532a987f18583beb10f0b849c9f9`, based on upstream NativeLink **1.8.6** `37f3b206a8e6d55613abae2b18a0665fff24e096`). One source tree serves all three roles (the hub, Linux workers, and macOS workers); Darwin-only code (`clonefile(2)`, local-network probe specifics) is `cfg`-gated on Linux. There are no per-role patch subsets or feature switches, the retired `*.patch` files have been removed. `config_test` rejects reintroduced patches; historical design and metric notes remain available through the pinned source links below.

- **Binary version string.** `build-worker.sh` stamps `BUILD.bazel` with `1.8.6+spinyfin.c19612069f4c` (upstream version plus the 12-character pinned fork commit SHA) so every hub, Linux worker, and macOS worker binary reports `nativelink 1.8.6+spinyfin.c19612069f4c` instead of `0.0.0`.
- **Two-repo change workflow.** Make NativeLink changes as real commits/PRs in `spinyfin/nativelink` targeting `v1.8.6-spinyfin` (fork CI runs `rustfmt`, `clippy`, and integration tests on Linux and macOS). After the fork PR merges, bump `NATIVELINK_COMMIT` in `build-worker.sh` in a `spinyfin/mono` PR, update the version string here, and run the [cross-host side-by-side canary](nativelink/release/README.md#validate-the-candidate-before-review) before review.
- **Hub and workers move together on upgrades.** An older binary rejects fields these configs use, and an older worker does not acknowledge a dispatch, which `dispatch_ack_timeout_s` relies on. Installation of the hub remains behind the separate [gated hub rollout](nativelink/release/README.md#hub-zstd-cas-rollout). The metrics and fork-cutover updates keep existing CAS namespaces; roll back the saved binary and config together if needed.
- **macOS signing stays in `build-worker.sh`.** `macos_metadata.py embed-build` still embeds `__TEXT,__info_plist` with the Local Network usage description, and `stamp_developer_id` still links `__DATA,__nlsign` so the Developer ID build carries a distinct `LC_UUID` (the fork omits both).

The table below summarizes the key changes carried on `v1.8.6-spinyfin` above upstream 1.8.6 (the fork's [SPINYFIN_PATCHES.md](https://github.com/spinyfin/nativelink/blob/v1.8.6-spinyfin/SPINYFIN_PATCHES.md) is the authoritative ledger):

| Change                                           | Runtime/build affected | Why                                                                                                                                        |
| ------------------------------------------------ | ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `rules-rust-objcopy` (fork ledger)               | all builds             | Pinned `rules_rust` omits `rust_objcopy` on its non-bootstrap `rust_toolchain`, breaking remote macOS `-Cstrip=debuginfo` builds.          |
| `macos-clonefile-executables` (fork ledger)      | macOS (`cfg`-gated)    | Upstream stages an executable as a hardlink out of the worker's store, and `rustc` then cannot load its own library.                       |
| `stale-entry-recovery` (fork ledger)             | macOS and Linux        | A store entry whose file is gone is never fetched again, and every action that needs the blob fails on that worker until it is restarted.  |
| `compressed-upload-restart` (fork ledger)        | the hub                | A compressed upload that is cut off fails the client's build instead of restarting.                                                        |
| `duration-histogram-buckets` (fork ledger)       | the hub                | Queue, total and stage duration histograms need finer boundaries between one and five minutes.                                             |
| `linux-test-spot-spillover` (fork ledger)        | the hub                | Opt-in overflow of Linux tests to Azure Spot workers when static capacity is full, with quarantine.                                        |
| `action-cache-hit-output-size` (fork ledger)     | the hub                | The dashboard needs the action cache hit rate by output size.                                                                              |
| `queued-priority` (fork ledger)                  | the hub                | A queued action keeps the priority of its first requester, and low-priority work can wait without limit.                                   |
| `executable-variant-single-flight` (fork ledger) | macOS and Linux        | Concurrent cold-cache copies of an executable can fail with `PermissionDenied` on `<variant>.tmp`, and a failed copy leaves `.tmp` behind. |

**Fork toolchain inputs.** Pinned NativeLink 1.8.6 overrides `rules_rust` to `hermeticbuild/rules_rust` commit `d11dcf615d6eddeb48d524d464563ca06c3b2a98`, whose `_build_file_for_rust_toolchain_template` sets `rust_objcopy` on `{toolchain_name}_bootstrap` only and omits it on the non-bootstrap `{toolchain_name}`. As a result `rust-objcopy` is omitted from the generated sysroot and declared `Rustc` action inputs; local macOS `darwin-sandbox` builds find it anyway through the `rustc` symlink into the local external repo, whereas macOS remote workers stage only declared inputs and fail `-Cstrip=debuginfo` compiles (including build scripts and `cargo_build_script_runner`) with `unable to run rust-objcopy: No such file or directory`. The fork carries a `rules_rust` diff setting `rust_objcopy = {rust_objcopy_label}` on the non-bootstrap `rust_toolchain` and carries no binary version marker because it changes only Bazel action inputs.

**Duration buckets.** NativeLink hard-codes OpenTelemetry histogram boundaries in `nativelink-util/src/metrics.rs`; there is no boundary setting in `hub.json5`. The fork retains every boundary and adds 90, 120, 180 and 240 seconds to queue time and total action duration (stage duration already had 120). These three histograms are recorded by the hub scheduler from completed action metadata, so worker binaries need no update. The worker keepalive-gap histogram already resolves the 30-second eviction window. Dashboard quantile expressions stay unchanged. After restarting the hub, allow at least the dashboard's five-minute rate window to fill before interpreting the new buckets; old history cannot gain precision retroactively. Each affected label set gains four bucket series (three for stage duration).

**Executable cloning in the fork.** Upstream stages an executable input as a hardlink out of the worker's store. On macOS dyld resolves `@loader_path` from whichever name of that inode the kernel reports, finds the store, and `rustc` fails with `Library not loaded: @rpath/librustc_driver-<hash>.dylib`. The fork stages executables with `clonefile(2)` instead, which gives each its own inode. It is the commit the workers already ran on 1.6.6 (`brianduff/nativelink` `3125a4fd`), carried forward; the fork ledger records its provenance. It is not upstream: [issue #3137](https://github.com/TraceMachina/nativelink/issues/3137) is open, and so are the two pull requests that address it differently (#3138, #3191). Do not turn on `directory_cache` in the worker config: it stages inputs by another path, which this implementation does not touch.

**Stale-entry recovery in the fork.** A worker's store answers "do you have this blob" from its index. If an entry's file is no longer on disk, the store still says yes, nothing fetches the blob, and every action that stages it fails: `executable-variant copy failed: … NotFound … Resolving executable variant for <digest>` for an executable input, `Could not make hardlink … file was likely evicted from cache` for a plain one. The failure is immediate, so the worker is free again at once and is handed the retries; one such entry for an input every test shares fails every test in the pool. This happened on a Linux worker on 2026-11-20, on 1.6.6, where a race in eviction left the entry behind. 1.8.6 closes that race and drops a stale entry when a blob is read through the store, but not on the two paths a worker stages inputs by; the fork covers those, so the blob is fetched again and the action runs. It is not upstream.

**Compressed-upload restart in the fork.** With `--remote_cache_compression` Bazel uploads a large blob as a compressed ByteStream write. When that stream is cut off (the likely cause is the `--remote_timeout` deadline on a big upload), Bazel resumes the standard way: `QueryWriteStatus`, then a new `Write` at `write_offset = committed_size`. 1.8.6 answers with the compressed bytes received so far, and then refuses any compressed `Write` that does not start at 0: `INVALID_ARGUMENT: Received out of order compressed data. Got N, expected 0 : In ByteStreamServer::write_compressed`. Bazel does not retry that, the upload fails, and the action result that needed it is never cached. The remote execution API makes the first offset of a compressed write an uncompressed one, so a non-zero resume is legal, and a server that cannot resume should answer 0 so that the client sends the blob again. The fork does that for an upload that is still in progress; an interrupted compressed upload costs a resend of the whole blob. It is [pull request #2891](https://github.com/TraceMachina/nativelink/pull/2891), unmerged, carried unchanged, and `main` and 1.8.6 have the same code, so a later release does not help until it is merged. The same bug in uncompressed uploads was fixed in [#2889](https://github.com/TraceMachina/nativelink/pull/2889) (1.8.0). Compression stays on: turning it off is not the remedy. The pull request's own test is the regression test: `build-worker.sh --role hub` runs it, and it fails on 1.8.6 at the `QueryWriteStatus` check.

Why 1.8.6 and not the 1.6.6 it replaces: on 2026-11-18 the 1.6.6 scheduler timed out operations on live workers after 5 s, evicted the workers, and went round again for hours while every client waited. The fixes, by the release that first had them:

| Fix                                                           | Release | What it changes                                                                               |
| ------------------------------------------------------------- | ------- | --------------------------------------------------------------------------------------------- |
| [#2797](https://github.com/TraceMachina/nativelink/pull/2797) | 1.7.3   | Any message from a worker counts as a sign of life, not only a keepalive; default 5 s → 10 s. |
| [#2826](https://github.com/TraceMachina/nativelink/pull/2826) | 1.7.3   | A live worker's action is no longer timed out over the worker's head.                         |
| [#2846](https://github.com/TraceMachina/nativelink/pull/2846) | 1.7.3   | A kill reaches an action that is fetching inputs or uploading, so it is acknowledged.         |
| [#2856](https://github.com/TraceMachina/nativelink/pull/2856) | 1.7.3   | A worker whose scheduler connection stalls reconnects instead of sitting idle.                |
| [#2900](https://github.com/TraceMachina/nativelink/pull/2900) | 1.7.6   | A clock step backwards no longer drops results and leaves actions executing.                  |
| [#2923](https://github.com/TraceMachina/nativelink/pull/2923) | 1.7.7   | Executing actions are swept on the scheduler's own clock, with or without a client.           |
| [#2925](https://github.com/TraceMachina/nativelink/pull/2925) | 1.7.7   | Keepalives report what a worker runs; what it no longer runs is queued again.                 |

The "Worker ids do not match" error that ended each round of the loop is gone as well: evicting a worker now skips an action that has already moved to another.

To move to a later fork commit or upstream release: merge the change into `spinyfin/nativelink` first, update `NATIVELINK_VERSION` / `NATIVELINK_COMMIT` in `build-worker.sh`, run `build-worker.sh` on a Mac, on a Linux worker host, and with `--role hub` on the hub's host (which runs each role's tests), run the cross-host side-by-side canary, and update the version in this file and in the two configs. `config_test` fails until they agree.

## Timeouts

Every value is written out in the config, including the ones that equal NativeLink's default, with its reason next to it. This is the same list in one place, with what a Bazel client is told when a limit is what ends its action.

| Setting                          | Value           | In     | What it bounds                                                                                     | What the client sees                                                                  |
| -------------------------------- | --------------- | ------ | -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| `worker_timeout_s`               | 30 s            | hub    | Silence from a worker before it is evicted and its actions queued again. Twelve missed keepalives. | Nothing: the action runs elsewhere.                                                   |
| `max_worker_loss_retries`        | 6               | hub    | Times one action may lose its worker. As many as the pool has workers.                             | `FAILED_PRECONDITION`: `The worker running this action was lost 7 times`              |
| `max_job_retries`                | 3               | hub    | Retries of an action after an internal error or a scheduler timeout.                               | `FAILED_PRECONDITION`: `Job cancelled because it attempted to execute too many times` |
| `max_timeout_retries`            | 1               | hub    | A command that timed out on one worker is tried once on another.                                   | `DEADLINE_EXCEEDED`: `Command … timed out after N seconds`                            |
| `no_worker_action_timeout_s`     | 120 s           | hub    | Wait of a queued action while no worker at all is connected.                                       | `FAILED_PRECONDITION`: `Action cannot be scheduled, no worker is connected`           |
| `unsatisfiable_action_timeout_s` | 300 s           | hub    | Wait of a queued action that no connected worker could run even when idle.                         | `FAILED_PRECONDITION`: `Action cannot be scheduled`                                   |
| `max_priority_bypass_s`          | 240 s           | hub    | Wait of a queued action before higher-priority work stops going ahead of it.                       | Nothing: the action runs next.                                                        |
| `hold_after_s`                   | 30 s            | hub    | Wait of a queued multi-CPU action before a matching worker is held to drain for it.                | Nothing: stops 1-CPU backfill on one worker until the large action fits.              |
| `max_hold_s`                     | 300 s           | hub    | Maximum time a worker is held before the hold expires and the worker returns to normal scheduling. | Nothing: worker returns to normal use; action enters cooldown before another hold.    |
| `max_held_workers`               | 2               | hub    | Maximum held workers across the whole scheduler (count; one per OS pool, macOS and Linux).         | Nothing: additional queued multi-CPU actions wait until an active hold ends.          |
| `max_action_executing_timeout_s` | 2700 s (45 min) | hub    | An action executing with no change of state, on a worker that still reports it.                    | `FAILED_PRECONDITION`: `Job cancelled …`, ending with the timeout that caused it      |
| `executing_sweep_interval_s`     | 30 s            | hub    | How late the limits on executing actions are noticed when no client is attached.                   | Nothing by itself.                                                                    |
| `unacknowledged_kill_timeout_s`  | 60 s            | hub    | Silence from a worker about an action it was told to kill, before the worker is evicted.           | Nothing: its other actions run elsewhere.                                             |
| `dispatch_ack_timeout_s`         | 20 s            | hub    | An action handed to a worker that never acknowledged it is queued again, untried.                  | Nothing.                                                                              |
| `client_action_timeout_s`        | 60 s            | hub    | How long a queued action outlives a client that has gone.                                          | Nothing: the client has gone.                                                         |
| `execute_stream_heartbeat_s`     | 30 s            | hub    | Quiet on an execution stream before the hub repeats the action's state.                            | Nothing.                                                                              |
| `max_download_timeout_s`         | 600 s           | worker | Fetching one action's inputs.                                                                      | `FAILED_PRECONDITION`: `Job cancelled …`, ending with the timeout that caused it      |
| `max_action_timeout_s`           | 1200 s          | worker | One command. Applies to an action with no timeout of its own, and caps one that has a longer one.  | `DEADLINE_EXCEEDED`, after `max_timeout_retries`                                      |
| `max_upload_timeout_s`           | 600 s           | worker | Uploading one action's outputs.                                                                    | `FAILED_PRECONDITION`: `Job cancelled …`, ending with the timeout that caused it      |
| `http2_keepalive_interval_s`     | 10 s            | worker | How often the worker pings the hub on its connection.                                              | Nothing.                                                                              |
| `http2_keepalive_timeout_s`      | 20 s            | worker | An unanswered ping before the worker reconnects. With the interval, 30 s: `worker_timeout_s`.      | Nothing.                                                                              |

Three of these depend on each other, and `config_test` checks the arithmetic: the hub's 45-minute ceiling is the sum of the worker's three limits plus five minutes, so that a worker's own, more specific error arrives first; a worker notices a dead connection (10 s + 20 s) no later than the hub evicts a silent worker (30 s); and `worker_timeout_s` is several keepalive intervals (a keepalive goes out every 2.5 s).

The worker's three limits are NativeLink's defaults, kept because nothing has measured this pool's longest fetch, command or upload. Lowering them, and the ceiling with them, needs that measurement first.

## What bounds a stuck action

A remote action that cannot make progress ends in one of the ways below. The times and the CI column are measured, with Bazel 9.1.0 against a 1.8.6 hub and two workers running these configs on one machine, unless a time is marked as derived from the settings. The developer column is measured for every worker freezing; the startup retry bounds below are derived for Bazel 9.3.3, superseding the older startup measurements; the during-a-build developer bound is derived from the watchdog's interval and probe timeout (it has not been measured against a frozen hub). The other rows follow from `--noremote_local_fallback` on `dev-remote`: an action whose remote execution failed for any reason but the action's own timeout fails the build. It runs on the Mac only with `--config=local-fallback`.

| What happens                                                 | What ends it                                                                                                                                            | How long                                                                                                     | CI step (`ci-remote`)                                                                                                                                                        | Developer's Mac (`dev-remote`)                                                                                                                                                                                                                 |
| ------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The worker running an action freezes or dies                 | `worker_timeout_s`; the action runs on another worker                                                                                                   | Evicted after 30 s                                                                                           | Succeeds                                                                                                                                                                     | Succeeds                                                                                                                                                                                                                                       |
| Every worker freezes or is gone                              | `worker_timeout_s`, then `no_worker_action_timeout_s`                                                                                                   | Failed 151 s after the freeze                                                                                | Fails: `Action cannot be scheduled, no worker is connected to the scheduler.`                                                                                                | Fails (the build stops); runs on the Mac only with `--config=local-fallback`                                                                                                                                                                   |
| Workers are evicted again and again (the loop of 2026-11-18) | `max_worker_loss_retries`                                                                                                                               | 3 to 6 min (derived: six losses of 30–60 s)                                                                  | Fails: `The worker running this action was lost 7 times`                                                                                                                     | Fails (the build stops); runs on the Mac only with `--config=local-fallback`                                                                                                                                                                   |
| A command hangs on a worker                                  | The test's own timeout, or `max_action_timeout_s`; then one more worker                                                                                 | At most 2 × 20 min (derived)                                                                                 | Fails with the timeout                                                                                                                                                       | Fails with the timeout                                                                                                                                                                                                                         |
| A worker reports an action as running and never finishes it  | `max_action_executing_timeout_s`                                                                                                                        | 45 min per attempt (derived)                                                                                 | Fails after the retries                                                                                                                                                      | Fails (the build stops); runs on the Mac only with `--config=local-fallback`                                                                                                                                                                   |
| The hub's process dies                                       | The connection breaks, then retryable RPC failures exhaust the client retrier                                                                           | CI: 4 s measured on 9.1. Developer: ~25.5 s of sleeps per failing RPC sequence, plus attempt time (derived)  | Fails: `(Exit 34): UNAVAILABLE: io exception`                                                                                                                                | Fails (the build stops); runs on the Mac only with `--config=local-fallback`                                                                                                                                                                   |
| The hub stops answering **before** a build starts            | CI: the status probe, retried with backoff for 180 s. Developer: 9 capabilities attempts of 60 s each plus retry sleeps                                 | CI: up to 180 s. Developer: ~565 s (9 × 60 + 25.5, derived); old Bazel 9.1 defaults measured 366 s and 369 s | The step fails, with an error annotation that names the executor and the probe result. Without the probe: `Failed to query remote execution capabilities: DEADLINE_EXCEEDED` | Fails (the build stops); runs on the Mac only with `--config=local-fallback`                                                                                                                                                                   |
| The hub stops answering **during** a build                   | Client status watchdog (same `/status` request as the CI start-of-step probe), repeated while bazel runs; stops the command after 8 bad checks in a row | ~2 to 3.3 min (derived: 8 bad checks in a row)                                                               | The command is stopped. An error annotation names the executor and the probe result. `timeout_in_minutes` is the last resort if the watchdog cannot run.                     | The in-flight bazel command is stopped and a line is written to that command's terminal (or `$TMPDIR/dev-remote-watchdog-<pid>.reason` if it has no tty). Stop and report it; a human owner may use `--config=dev-local` to finish on the Mac. |

### Developer retry budget (Bazel 9.3.3)

`dev-remote` sets `--remote_retries=8`, `--remote_retry_max_delay=15s`, `--remote_timeout=60s` and `--noremote_local_fallback`. Healthy RPCs incur no retry delay. Eight sleeps starting at 100 ms and doubling total 25.5 s nominal (about 23-28 s with jitter; the 15 s cap is never reached). A refused connection or DNS failure therefore fails the build in about that window plus attempt time, with `Failed to query remote execution capabilities: ... <endpoint>`. A black-holed address (tailnet down) hit gRPC's 30 s connect timeout and failed after that. Measured: a refused loopback port failed in 25 s of build time, an unroutable CGNAT documentation address in 55 s, both including unrelated analysis and compile time. [RemoteOptions](https://github.com/bazelbuild/bazel/blob/9.3.3/src/main/java/com/google/devtools/build/lib/remote/options/RemoteOptions.java) defines the 60 s timeout; [RemoteRetrier](https://github.com/bazelbuild/bazel/blob/9.3.3/src/main/java/com/google/devtools/build/lib/remote/RemoteRetrier.java) defines the backoff.

For a hub that accepts connections but never answers `GetCapabilities`, each of the 9 attempts gets a fresh deadline: `(remote_retries + 1) × remote_timeout + backoff = 9 × 60 + 25.5`, roughly **9 minutes** (derived, not measured) before the build fails. This is not the unreachable case; the running-build watchdog below and the status probe cover a silent hub.

The retry flags are global to the remote cache and executor retriers, not scoped to startup. After a mid-build disconnect each exhausted retry sequence spends about 25 s in sleeps plus attempt time, and the build fails instead of running the action locally. Execution streams have no `remote_timeout` deadline, and the watchdog deliberately ignores unreachable/refused connections.

A longer retry budget (historically 20 retries, 185-226 s of sleeps, with fallback always on) makes an unreachable endpoint look like a hang, and when Tailscale dropped every agent build fell back to local execution at once (load average above 120). The only fallback is the explicit, human-only `--config=local-fallback`; agents must not use it. `--config=dev-local` remains the way to run one command on this Mac without the endpoint. CI retry settings are unchanged.

A scheduler that still answers its status page but stops completing actions is a different row: NativeLink 1.8.6 fails those actions itself (`no_worker_action_timeout_s`, `max_worker_loss_retries`, `max_action_executing_timeout_s`), and the developer build then fails unless `--config=local-fallback`, or the CI annotation applies. The last row is only the hub that goes silent.

Bazel 9.1 puts no deadline on an execution call: `--remote_timeout` covers cache calls only, and the flag that used to cover execution (`--experimental_remote_execution_keepalive`) is a no-op since 9.0. `--grpc_keepalive_time` **is** on by default in 9.1, at 60 s (pings after that much quiet, while a call is pending; 0 disables them). `dev-remote`, `ci-remote` and `ci-remote-linux` set `--grpc_keepalive_time=30s --grpc_keepalive_timeout=20s` so those values live in the rc files, and so a future Bazel that defaults them to 0 still pings. They are not the bound for a stopped hub. Measured with keepalive on at the 60 s default: with the hub's process stopped in the middle of an action, the build was still waiting, with no error, 17 minutes later. When the hub was allowed to run again the build carried on and finished by itself, which is also what a restart of the hub does to builds that are waiting on it. The 30 s / 20 s values were not re-measured; the 60 s measurement is why the bound is the status watchdog instead.

So, for a hub that stops answering:

- **A CI step that starts** asks the hub for its status page first (`.buildkite/steps/remote-execution.sh`) and retries with backoff for 180 s. If there is still no answer (curl exit 28) or the answer is 503, the step fails with an error annotation that names the executor; it does not build on the agent. A TCP connection is not enough: the kernel accepts one for a process that has stopped. Any other probe failure (reset, TLS, no route) is treated as "no status page" and the step still executes remotely.
- **A CI step that is running** is bounded by the status watchdog in `ci-env.sh`: every 15 s it repeats that same request for every bazel client the step started, including ones repobin and checkleft launch themselves. If the hub accepted a connection and then does not answer (or answers 503) on **8 checks in a row** (see "How long the watchdog waits"), it stops those bazel clients and annotates the build with the executor's host, port and probe result. Every bad check is logged to the step's output with its count. An unreachable hub is not treated as stuck. `timeout_in_minutes` on every remote-enabled step (`pipeline.yml`, the release fragment in `pipeline-verify.yml`, and the integrity pipeline) is the last resort if the watchdog cannot run (no curl); a Buildkite SIGTERM then names the executor immediately and runs a short (3 s) probe to amend the annotation.
- **A developer's build that is running** is bounded by `dev-remote`'s workspace-status command (`tools/remote-execution/dev-remote-workspace-status.sh`): the same status request, against the endpoint in `~/.bazelrc`. If the hub accepted a connection and then does not answer (or answers 503) on 8 checks in a row, it writes why to the in-flight bazel command's terminal and stops that command. Every bad check, with its count, is appended to `$TMPDIR/dev-remote-watchdog.log`, so a near-miss is visible afterwards. `--config=dev-local` restores the default stamp script, so the watchdog does not run. An unreachable hub is not treated as stuck. Stop and report it; a human owner may use `--config=dev-local` to finish on the Mac.
- The hub's health check reports it within a minute (next section), and restarting the hub releases every waiting build.

### How long the watchdog waits

The watchdog does not stop a build on one bad check. It stops it after `N = 8` consecutive bad checks (`503` or `timeout`, counted together); any other answer, including a good `200` or an unreachable hub, resets the count. `N` is `REMOTE_STATUS_STUCK_AFTER_DEFAULT` in `remote-status.sh`, shared by the developer watchdog (override: `DEV_REMOTE_WATCHDOG_CONSECUTIVE_BAD`) and the CI watchdog (`CI_REMOTE_WATCHDOG_CONSECUTIVE_BAD`).

- **What a brief stall looks like.** The hub's 503 comes from one indicator: the CAS filesystem store's own `stat` probe, which gives up after a hard-coded 2 s, so one slow `stat` is enough. On 2026-11-27, 4 probe timeouts between 22:22:32 and 22:23:41 UTC stopped 3 developer builds on the old stop-on-first-bad-check rule. The hub's once-a-minute health check saw no 503 on either side, so the stall lasted seconds; the longest span was under about 70 s. Those 4 are the only probe timeouts in the hub's journal from 2026-11-20 onward.
- **Tolerance.** At a 15 s interval, 70 s of continuous 503s is at most 5 bad checks in a row, so 8 rides it out with margin: a stall of up to 7 bad checks, about 105 s of 503s, never stops a build.
- **Worst case for a hub that stays stuck.** A stopped hub process (the row above) answers every check with `timeout`, each a 15 s wait plus the 10 s probe, so the 8th bad check is about 8 × 25 s = 200 s (3.3 min) after the hub stalled. A hub that keeps answering 503 returns promptly, so about 8 × 17 s = 2.3 min. Both are within the few minutes the build would otherwise lose, against the 17 minutes or more measured with no watchdog.
- The start-of-step probe in CI retries for 180 s and then fails the step; the developer's before-a-build check is unchanged. Both run before any work is in flight, and a hub that is not answering then is still not used.

A per-RPC deadline in the client would fail the Execute call itself, so a developer build would stop (or run on the Mac only with `--config=local-fallback`). That needs Bazel 9.3 or later (`--remote_grpc_service_config`). The status watchdog is the bound on 9.1.

## Health check

`hub-health.sh` runs on the hub every minute and prints one line:

```
healthy: 6/6 workers, 18 of 66 slots busy, 0 queued; last 600s: 0 forced evictions, 0 operation timeouts, 0 lost results, 412 log lines
UNHEALTHY: no worker is connected; 4 workers were evicted for being silent or for not acknowledging a kill in the last 600s (limit 2) | 0/6 workers, …
```

It exits non-zero while the hub is unhealthy, so the unit's state is the signal:

```sh
systemctl --user is-failed nativelink-macos-hub-health.service   # "failed" while unhealthy
journalctl --user --unit nativelink-macos-hub-health.service --since -1h --output cat
```

Because `nativelink-macos-hub-health.service` runs as a `bduff` user unit while reading the system hub unit's journal with `journalctl --quiet --unit nativelink-macos-hub.service`, `journald` must keep its default `SplitMode=uid` (so entries from `User=bduff` land in a journal `bduff` can read) or `bduff` must be in the `systemd-journal` group; otherwise `--quiet` hides permission errors as an idle window.

The exporter's kernel journal follower (`journalctl --dmesg`, see "Hub metrics") needs more: kernel entries are in the system journal, so `SplitMode=uid` does not make them readable. `bduff` must be root or in the `systemd-journal` or `adm` group. Hub deploy preflight refuses to proceed if `bduff` cannot read a kernel entry, unless `health_env` in `nativelink/release/hub.json` sets `NL_HEALTH_KERNEL_JOURNAL_WATCH` to `0`. A running `bduff` user manager does not pick up a new group, and the exporter runs under it, so after adding the group restart the manager (`sudo systemctl restart "user@$(id -u bduff).service"`, which restarts all of `bduff`'s user units) or reboot.

What makes it unhealthy, and why each limit is where it is:

| Condition                                                                                                     | Limit           | Reason                                                                                                                                                                                                                                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The status page does not answer in 10 s, or answers 503                                                       | —               | For the filesystem CAS store, the hub's own `stat` probe gives up after 2 s (hard-coded in NativeLink, `nativelink-store/src/filesystem_store.rs:2377`) and the status page answers 503. The outer per-indicator limit is 5 s (`health_server.rs:40`), which that probe does not reach. No answer in 10 s is a process that is not serving. |
| Fewer workers connected than `NL_HEALTH_EXPECTED_WORKERS`                                                     | the pool's size | A worker that lost its connection and cannot end an action it was running does not come back by itself (see "Recovery").                                                                                                                                                                                                                    |
| Workers evicted for silence or for ignoring a kill, in the last 10 min                                        | more than 2     | One is a Mac that rebooted. On 2026-11-18 it was 41 closed worker connections in the hour. A worker that disconnects by itself (a restart) is not counted.                                                                                                                                                                                  |
| Actions the scheduler timed out, in the last 10 min                                                           | more than 4     | In 1.8.6 a live worker's action is not timed out, so each of these is an action whose worker went silent or that hit a ceiling.                                                                                                                                                                                                             |
| Actions queued again because their worker no longer had them, in 10 min                                       | more than 4     | A result lost between a worker and the hub. One is a blip; a run of them is a connection that keeps breaking.                                                                                                                                                                                                                               |
| The oldest queued action is older than 5 min **and** a worker has free capacity for that action's `cpu_count` | 300 s           | Work, capacity the action can use, and nothing moving. A 4-CPU action waiting beside 1–3 free CPUs is waiting for CPUs, not a stuck scheduler. With every usable CPU busy a long queue is only a busy pool, and is not reported.                                                                                                            |

These limits have not yet run against a day of real traffic on 1.8.6. Expect to adjust them in the first week; they are read from `hub.env` (the script's header lists them). Because the gated hub rollout renders `hub.env` from `nativelink/release/hub.json` and fails closed in preflight on unmanaged host-only keys, declare any `NL_HEALTH_*` overrides under `health_env` in [`nativelink/release/hub.json`](nativelink/release/hub.json) rather than editing `hub.env` by hand; a changed default belongs in the script with its reason.

**The alert.** Declare `NL_HEALTH_ALERT_CMD` (and, if needed, `NL_HEALTH_STATE_FILE`) under `health_env` in `nativelink/release/hub.json` (rendered into `hub.env` on the next gated hub rollout) to run whatever should tell a person. It runs when the hub becomes unhealthy, again when it recovers, and when the check cannot run, with the line in `NL_HEALTH_LINE` and `unhealthy`, `healthy` or `error` in `NL_HEALTH_STATE`. A repeating configuration error (a missing `NL_HUB_ADMIN_LISTEN`, a bad argument) alerts once: the check keeps its last state in `NL_HEALTH_STATE_FILE` before it validates anything. Until the command is set, the signal is the unit's state and nothing pushes it anywhere.

**In CI.** A step that fails because the executor failed says so on its build page: `ci-env.sh` recognises the errors in the table above in the log of a failed bazel command and adds an annotation that names the reason and points here. A step whose executor was unreachable after the start-of-step retry window fails with an error annotation; it does not build on the agent.

The check only reports. It does not restart the hub, and nothing else does on a schedule or on a failed check: a scheduler that is running and not scheduling is a fault to look at, and a restart destroys what there is to look at.

## Hub metrics

Two exporters run on the hub so Prometheus can see what NativeLink's own metrics omit: whether the hub has restarted (including an OOM kill), each worker's slots, and how the CAS is filling and evicting.

**Restarts and hub memory.** The hub is a system unit (`User=bduff`), so `systemctl show` reads it without `--user`. `hub-textfile-metrics.sh` runs as root every 30 s (`nativelink-hub-textfile.timer`) and writes `/var/lib/prometheus/node-exporter/nativelink_hub.prom` atomically. The figures are systemd's `NRestarts`, the current main process start time, whether the unit is active, the last `Result` (so an `oom-kill` is visible), the last main-process exit status, and the unit's cgroup memory (`MemoryCurrent` and `MemoryPeak`, exported as `nativelink_hub_memory_current_bytes` and `nativelink_hub_memory_peak_bytes`). The script only reads the unit; it never restarts it.

**Slots, store health, journal events, and CAS.** `worker-slots-exporter.py` listens on `127.0.0.1:9108/metrics`. On each scrape it asks the hub's admin API (loopback, `NL_HUB_ADMIN_LISTEN`) for each worker's slots, running actions, and static/total/ephemeral/per-OS connected worker counts (`nativelink_hub_connected_workers`, `nativelink_hub_total_connected_workers`, `nativelink_hub_ephemeral_connected_workers`, `nativelink_hub_unexpected_workers`, `nativelink_hub_connected_workers_by_os`, `nativelink_hub_connected_workers_by_tier`, `nativelink_pool_worker_slots_by_tier`, `nativelink_pool_worker_running_actions_by_tier`, plus `nativelink_hub_expected_workers` from `NL_HEALTH_EXPECTED_WORKERS` or derived from `NL_HEALTH_STATIC_WORKERS`). Worker host labels come from `platform_properties["worker-host"]` (validated against `[a-z][a-z0-9-]*`) with UUID-aware `<host>-<uuid>` fallback so both hyphenated names (`az-spot-1`, `az-spot-2`) and single-word names (`azurespotalpha`, `azurespotbravo`) stay distinct instead of collapsing onto their first hyphen prefix. A background thread probes `http://$NL_HUB_ADMIN_LISTEN/status` every 15 s (10 s timeout) so a stalled store health check never blocks `/metrics` scrapes, exporting `nativelink_hub_status_up`, `nativelink_hub_status_http_code`, `nativelink_hub_status_duration_seconds`, and `nativelink_hub_status_probes_total{outcome}`. A second background thread confirms journal access with `journalctl --unit nativelink-macos-hub.service --output json --all --lines=1`, then follows with `--follow --no-tail --after-cursor <cursor>` and counts `FilesystemStore::check_health: stat timed out`, kill-ack and silence worker evictions (separating approved elastic Spot silence timeouts into `nativelink_hub_ephemeral_worker_silence_evictions_total` when `NL_HEALTH_EPHEMERAL_WORKERS` is configured, while keeping kill-ack evictions and static/unapproved silence evictions on the primary fault counters), scheduler `Action.timeout` (`Timing out operation`), `Action ended by a kill`, `Command timed out on the worker`, compressed-upload decoded-size errors, and filesystem-store writes that failed with ENOSPC (`nativelink_hub_store_enospc_errors_total`, one per failed write: only the `nativelink_store::filesystem_store` line counts, not the bytestream server's echo), with every counter initialized to `0` on exporter start. A third thread follows the kernel journal (`journalctl --dmesg`, same access check and cursor resume) and counts ext4 `Directory (ino: N) index full` warnings (`nativelink_hub_ext4_dir_index_full_total`, with `nativelink_hub_kernel_journal_watch_up`); a store's flat `d2` directory hitting the ext4 index limit makes every new entry fail with ENOSPC although the disk has space, which is why hub deploys require `large_dir` on the data filesystem ([release README](nativelink/release/README.md#headcrash-disk-preflight)). Setting `NL_HEALTH_KERNEL_JOURNAL_WATCH=0` under `health_env` in `nativelink/release/hub.json` turns that thread off; it then exports no kernel series and the monitoring-unavailable alert ignores it. `--all` keeps fields over 4096 bytes as text; a null or byte-array `MESSAGE` is treated as empty so the cursor still advances. The fork's `cache-events` instrumentation emits classified insertions, removals and duplicate uploads, true LRU ages and block-rounded occupancy directly from NativeLink. The exporter uses one statvfs call for whole-volume usage and performs no directory walk or rename-based eviction inference. See [metric definitions and capacity accounting](https://github.com/spinyfin/mono/blob/c619f0c9fc91f8f4e1d127b497b7b50202c1a2ef/tools/remote-execution/nativelink/patches/cache-events.md). The fork's `store-lookups` instrumentation counts lookup hits, misses and served bytes separately for the small CAS, large CAS and action cache, with existence checks apart from reads; see [what each count means](https://github.com/spinyfin/mono/blob/c619f0c9fc91f8f4e1d127b497b7b50202c1a2ef/tools/remote-execution/nativelink/patches/store-lookups.md). The exporter only reads; it never changes the hub.

**Grafana dashboards and alerting.** Grafana on `headcrash` file-provisions dashboards from `/etc/grafana/nativelink-dashboards` via `/etc/grafana/provisioning/dashboards/nativelink.yaml` (`updateIntervalSeconds: 30`, `allowUiUpdates: false`). Buildkite publishes the four dashboards and that provider from `grafana/` after a change merges to `main` ([grafana/README.md](grafana/README.md)). Unified Alerting rules still live in `grafana/alerting/*.yaml` and are copied onto `headcrash` by hand ("Installing or updating hub files"); Grafana loads them on startup/restart. Prometheus on `headcrash` has no Alertmanager configured and Grafana's default notification receiver is `empty`, so provisioned alert rules evaluate and surface in Grafana's Alerting UI immediately; external paging requires adding a Grafana contact point.

The monitoring-availability rule fires after 3 minutes if the exporter scrape fails, the journal cannot be read or followed, the last status probe is over 90 seconds old, `nativelink_hub_start_time_seconds` or `nativelink_hub_expected_workers` is missing, or the `nativelink_hub.prom` textfile is more than 120 seconds stale. The status-probe and workers rules `and on()` against those two series and stay silently Normal (`noDataState: OK`) when either is absent, so losing the node_exporter textfile or `NL_HEALTH_EXPECTED_WORKERS` is a monitoring-availability failure. Journal reconnects resume from the last processed cursor; exporter process restarts establish a new tail.

A planned hub restart is one change of `nativelink_hub_start_time_seconds`, after which uptime grows past the 120s/180s gates on the status-probe and workers rules. Those gates keep a 10-20s restart from paging, but a hub that crash-loops every 60-170s never reaches them. The restart-loop rule fires when that start-time gauge changes at least three times in 30 minutes.

**Alert preview without production changes.** On the Grafana host with Python 3 and PyYAML, run `python3 <checkout>/tools/remote-execution/grafana/preview-alerts.py <checkout>/tools/remote-execution/grafana/alerting/nativelink-hub.yaml http://localhost:3000`. This calls Grafana’s `/api/v1/eval` preview API with synthetic source series and the committed query operators and thresholds. It asserts the Alerting threshold for all nine rules, each burst branch separately, a single restart staying Normal, and each monitoring failure separately (including a missing start-time series, a missing expected-workers series, and a stale hub textfile); healthy monitoring must return Normal. The preview evaluates conditions immediately and does not wait through the rules’ pending periods or deliver notifications.

**Client Mac watchdog stops.** `dev-remote-workspace-status.sh` writes watchdog stops only to local `$TMPDIR/dev-remote-watchdog.log` on each developer Mac. Developer laptops are not scraped by Prometheus on `headcrash`, run no exporter or log shipper, and `headcrash` runs no Loki or Pushgateway. Collecting client watchdog stops centrally would require either a lightweight local textfile/exporter on each Mac scraped over Tailscale, or a small push endpoint (Prometheus Pushgateway or Loki) on `headcrash` with a non-blocking log-shipper on each Mac.

Neither exporter binds anything but loopback. Copying the files onto the host is in "Installing or updating hub files"; identical content is a no-op and does not restart the hub.

## fseventsd monitoring

`fseventsd` on the 16 GB Macs has leaked anonymous memory well past physical RAM, spilling into swap files on the internal SSD (`/System/Volumes/VM/swapfile*`) until disk space runs out:

- On **2026-11-30**, `fseventsd`'s physical footprint reached 19 GB on `rascal` (17.5 GB swap) and 10 GB on `arbitrary` (11.0 GB swap) after 10 days 22 hours of uptime.
- On **2026-12-06**, `zakalwe`'s `fseventsd` (up 5 days 19 hours) reached a **20–21 GB physical footprint** while its resident set (`RSS`) was only 4.4–8 GB (because XNU compressed and paged out the leaked pages). Between 01:00 and 13:00 CST, `zakalwe`'s swap grew from 0 to 16 GB on the internal disk and took free space down to **106 MB**, failing every remote action routed to `zakalwe`. `arbitrary` was simultaneously at 13.4 GB of 14 GB swap, and `rascal` had grown back to ~1.0 GB (almost all compressed) after 5.5 days against a healthy 26 to 37 MB.

**Why `mono#4363` did not restart `fseventsd` on `zakalwe` on 2026-12-06.** Four factors combined:

1. **Only the unprivileged exporter had ever been deployed.** On 2026-11-30, `install-fseventsd-monitor.py` installed only the user LaunchAgent `com.brianduff.fseventsd-monitor` (`~/.local/lib/fseventsd-monitor/fseventsd_exporter.py`). That agent is strictly read-only, and without passwordless `sudo` (unavailable on these hosts) a user agent cannot signal root's `fseventsd` (`Operation not permitted`).
2. **Disconnected manual installer.** `mono#4363` merged at 12:51 CST on 2026-12-06 (after `zakalwe`'s swap had already filled its disk) as a separate root script (`install-fseventsd-watchdog.py`) outside `install-fseventsd-monitor.py`, and nothing in CI deploys LaunchDaemons to the Macs.
3. **Silent absence across installer, exporter, and Grafana.** Running `install-fseventsd-monitor.py` succeeded without checking whether `com.brianduff.fseventsd-watchdog` existed; `fseventsd_exporter.py` omitted `fseventsd_watchdog_up` completely when `/private/var/db/fseventsd-watchdog/state.json` was absent; and `mac-fseventsd.yaml` set `noDataState: OK` with no rule alerting on a missing or stopped watchdog.
4. **Conditional `zakalwe` wording.** Earlier runbook text listed `zakalwe` only "if still in the pool" even though `zakalwe` is an active worker in `prometheus/prometheus.yml` receiving remote actions.

Each Mac therefore runs **both** the unprivileged read-only exporter (`com.brianduff.fseventsd-monitor`) and the narrowly scoped root LaunchDaemon (`com.brianduff.fseventsd-watchdog`), deployed and verified together through `install-fseventsd-monitor.py`, with loud failures in the installer, in Grafana (`mac-fseventsd-watchdog-missing`), and in Darwin CI preflight (`.buildkite/steps/macos-fseventsd-watchdog-check.sh`) whenever the watchdog is missing, stopped, or stale.

**What runs where.** `fseventsd/fseventsd_exporter.py` runs on every Mac (`anaplian`, `arbitrary`, `determinist`, `rascal`, `skaffen`, `zakalwe`) as the launchd agent `com.brianduff.fseventsd-monitor`, as the logged-in user, and listens on `127.0.0.1:9112` and on the host's Tailscale address. `fseventsd/fseventsd_watchdog.py` runs on every Mac as the root LaunchDaemon `com.brianduff.fseventsd-watchdog` from `/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py`. Prometheus on `headcrash` scrapes port 9112 every 30 s as job `fseventsd`, with the same `instance` label as the `node` job. The dashboard is **Mac fseventsd** (`grafana/dashboards/mac-fseventsd.json`) and the alert rules are in `grafana/alerting/mac-fseventsd.yaml`.

**What the exporter measures, without root.**

- `fseventsd_phys_footprint_bytes` and `fseventsd_compressed_bytes` are `top`'s MEM and CMPRS columns for the `fseventsd` process, sampled once a minute. `top` is setuid root, which is why it can read a root-owned process; `footprint`, `vmmap` and libproc's `proc_pid_rusage` all refuse (`EPERM`) for another user's process. `top` prints rounded sizes: whole megabytes up to 9999 MB, whole gigabytes above that.
- `fseventsd_resident_bytes`, `fseventsd_cpu_seconds_total`, `fseventsd_pid` and `fseventsd_start_time_seconds` come from `ps`. A change of the start time is a restart; `fseventsd_up` is 0 when no process is found, and `fseventsd_monitor_footprint_up` is 0 when a process is found but `top` gave no footprint (the "monitoring unavailable" alert fires on either).
- `fseventsd_watchdog_installed` and `fseventsd_watchdog_up` are emitted on every scrape, even when `/private/var/db/fseventsd-watchdog/state.json` does not exist yet: `fseventsd_watchdog_up` is `1` only when `/Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist` and `/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py` are installed and `state.json` has a completed non-failing check newer than `watchdog_max_age` (15 minutes), and `0` otherwise.
- `fseventsd_threads`, `fseventsd_ports`, `fseventsd_mach_messages_sent_total` and the page-fault counters are `top`'s too. Every client stream adds a thread and ports in `fseventsd`.
- `fseventsd_event_ids_total` is the host's newest FSEvents event id (`FSEventsGetCurrentEventId`). Its rate is the event volume of the whole host and does not depend on the exporter's own stream. Ids advance about five times faster than events reach a stream (measured on `rascal`: 12,800 to 36,700 ids per second against 2,300 to 8,200 delivered).
- `fseventsd_monitor_events_total{prefix}` counts the events an `FSEventStream` on `/` delivers, by path prefix. Each event is counted once, under the longest exported prefix of its directory, so the series partition the events and a subtree is a regex on the label.
- `fseventsd_monitor_stream_drops_total{reason}` counts events `fseventsd` or the kernel marked as dropped before delivery. While it rises, the per-prefix counts undercount.
- `fseventsd_log_events_total{event}` and `fseventsd_client_registrations_total{process}` come from `fseventsd`'s own messages in the unified log, which an admin user can follow without root (`log stream --predicate 'subsystem == "com.apple.fsevents"'`). `fseventsd` logs `fsevent_add_client: no bundle id available for pid N` for every stream registered by a process without a bundle id, which on a CI host is nearly every client; the exporter looks the pid up and counts the registration under its command name (30 names at most). That is how often each command opens a stream, not which streams are open now. Its errors are counted by kind. One kind matters most: `event_table_too_large` is the message `event table has grown too large. (filled 196608 / mask 0x3ffff)`, logged once within minutes of the start of each of the three runaways of 2026-11-30 and on no host that stayed small.

**How the prefixes stay bounded.** The exporter does not know in advance which directories are busy, so it learns them. A prefix is exported once it carries 2% of a minute's events (and at least 200) for two minutes in a row; it then starts at zero and stays. What it carried before stays under its exported ancestor, or `other`, so counters never jump. A prefix may reach four components below `/Users/<user>` or `/Volumes/<volume>`, and three elsewhere; `/private/var/folders` and `/private/tmp` are one bucket each. Each `/Users/<user>` and `/Volumes/<volume>` is exported the first time an event names it (eight at most), so a volume's share is reported however small it is. Below those a prefix is skipped when its lasting children carry nearly all of it, so `~/nativelink` and `~/nativelink/v1.8` are not labels and `~/nativelink/v1.8/work` is. The children of a directory that has had more than 48 distinct children are never exported (Bazel sandboxes, test directories), and neither is a directory named by a UUID (NativeLink's `work/<action>` directories): their events stay with the parent. At most 40 label values exist per exporter process. The exporter never opens, lists or stats the paths it counts: they are only strings from the event stream.

**What it costs.** Measured on `rascal` on 2026-11-30 under CI load (12,800 to 36,700 event ids per second):

- The exporter itself used 1.0% to 3.1% of one core and 26 MB resident. `top` is the largest fixed part: about 0.25 s of CPU per sample, one sample a minute.
- The subscription costs `fseventsd` CPU: 3.6 to 4.2 µs per event id without the exporter's stream, 7.0 to 7.5 µs with it. That is 5% to 12% of one core at the rates above. `fseventsd`'s footprint was 5.2 to 5.7 MB without the stream and 5.5 to 6.6 MB with it. Asking for directory-level events instead of file-level ones, a shorter or longer latency, and a higher QoS for the delivery queue each measured the same.
- If handling events ever takes more than a quarter of a core over a minute, the exporter stops its stream for ten minutes (`fseventsd_monitor_throttles_total`), so that it cannot become a client `fseventsd` has to queue for.

To keep the process figures and drop the subscription on a host, re-run `install-fseventsd-monitor.py` with `--config '{"stream": false}'`; `"log_stream": false` stops it following the log. On `determinist`, whose `fseventsd` was already in a runaway when the exporter arrived, the footprint grew at the same rate with the stream on (107 to 156 MB a minute) and off (107 to 141 MB a minute): the subscription is not what makes it grow.

**Which processes hold event streams right now (root only, optional).** The log shows registrations by command-line tools, not which streams are still open, nor a client that has stopped reading. For that: a client of `fseventsd` is on the other end of one of its Mach ports, and only root can read the port space of a root-owned daemon: `lsmp -p <fseventsd pid>` answers `task_for_pid() failed` for anyone else. So this is a separate program, `fseventsd/fseventsd_clients.py`, that a launchd daemon runs as root every five minutes. It runs `lsmp` once, counts the ports by the process on the other end, and writes `/private/var/run/fseventsd-clients.json`; the unprivileged exporter serves that as `fseventsd_client_ports{process}`, `fseventsd_client_processes{process}` and `fseventsd_client_queued_messages{process}` while it is less than 30 minutes old. The census is of Mach connections, so it also lists the daemons every process talks to (`launchd`, `logd`, `notifyd`). The ones to look at are a process with many ports, one whose count keeps growing, and above all one with messages queued: `fseventsd` delivers events as Mach messages, so a queue that stays full belongs to a client that has stopped reading its stream. Until it is installed the dashboard's table of connections is empty and everything else works.

The collector has not been run as root on these hosts yet: its parser is written against the format strings in the `lsmp` binary of macOS 27, not against real output for `fseventsd`. Read what `--print` shows on the first run before trusting the series.

It needs these commands on each Mac, by someone who can `sudo` there. The program is installed root-owned, outside any home directory, so that no unprivileged user can change what root runs:

```sh
REPO=<checkout>/tools/remote-execution/fseventsd
sudo install -d -o root -g wheel -m 755 /usr/local/libexec/fseventsd-monitor
sudo install -o root -g wheel -m 755 "$REPO/fseventsd_clients.py" /usr/local/libexec/fseventsd-monitor/fseventsd_clients.py
# Look at what it finds before scheduling it.
sudo /usr/bin/python3 /usr/local/libexec/fseventsd-monitor/fseventsd_clients.py --print
sudo install -o root -g wheel -m 644 "$REPO/com.brianduff.fseventsd-clients.plist" /Library/LaunchDaemons/com.brianduff.fseventsd-clients.plist
sudo launchctl bootstrap system /Library/LaunchDaemons/com.brianduff.fseventsd-clients.plist
```

To remove it: `sudo launchctl bootout system/com.brianduff.fseventsd-clients`, then delete the plist, `/usr/local/libexec/fseventsd-monitor/fseventsd_clients.py` and `/private/var/run/fseventsd-clients.json`. Keep `/usr/local/libexec/fseventsd-monitor` when the watchdog is installed (it shares that directory). Its log is `/private/var/log/fseventsd-clients.log`.

**Automatic restarts (`fseventsd` watchdog, root LaunchDaemon).** Root-causing the `fseventsd` memory leak remains open. Until the underlying leak is found and fixed, `fseventsd/fseventsd_watchdog.py` mitigates swap and disk exhaustion across all six macOS CI and remote-build hosts (`anaplian`, `arbitrary`, `determinist`, `rascal`, `skaffen`, `zakalwe`) by restarting `fseventsd` automatically when its XNU physical footprint crosses a threshold, without broad passwordless `sudo`, without disabling SIP, and without hiding the leak from monitoring.

- **Metric that tracks the bloat (physical footprint, not RSS).** LaunchDaemon `com.brianduff.fseventsd-watchdog` runs as root every 3 minutes (`StartInterval: 180`, configurable) and reads `fseventsd`'s exact XNU physical footprint (`ri_phys_footprint`, plus `ri_resident_size` for diagnostic logging) directly in-process via `libproc`'s `proc_pid_rusage` (`RUSAGE_INFO_V2`). Physical footprint charges resident, compressed, and swapped anonymous memory — the 20–21 GB metric that filled `zakalwe`'s swap while `RSS` stayed at 4.4–8 GB — and reading it directly from the kernel avoids spawning `/usr/bin/top` under swap pressure (`--dry-run` without root falls back to setuid `top`'s `MEM` column).
- **Threshold, hysteresis, and cooldown.** At or below the trigger threshold (default **512 MiB** / 3.1% of 16 GB RAM, configurable via `--threshold-mb`), the watchdog takes no action: a healthy daemon (26 to 37 MB, or 233 MB after 11 days) is never restarted, while any leak is caught ~40× before the 20 GB bloat that filled `zakalwe`'s internal disk. Restarts are rate-limited to at most one per **30 minutes** (default `min_restart_interval_seconds: 1800`, configurable via `--min-restart-interval-minutes`) with a **384 MiB** hysteresis clear threshold (75% of trigger threshold, configurable via `--clear-threshold-mb`): if `fseventsd` breaches 512 MiB again within 30 minutes of a restart, the watchdog suppresses the restart, logs an `ALERT:` line, sets `fseventsd_watchdog_rate_limited` to `1` and increments `fseventsd_watchdog_rate_limited_total` so Grafana fires `mac-fseventsd-watchdog-rate-limited`, holding `rate_limited = 1` until the footprint drops to or below 384 MiB or a post-cooldown restart succeeds.
- **Narrowly scoped root restart, SIGKILL escalation, and logging.** Above 512 MiB outside the cooldown window, the watchdog atomically persists the restart-attempt timestamp first, runs `/usr/bin/killall fseventsd` (`SIGTERM`; `launchd` respawns `com.apple.fseventsd`), escalates once to `SIGKILL` (sent only to the old PID via `os.kill`) if the old PID has not exited after `sigterm_grace_seconds` (15 s), polls up to 60 s until a new `fseventsd` PID is running with a fresh footprint reading, and logs the before/after PID, physical footprint, and RSS to `/private/var/log/fseventsd-watchdog.log`.
- **Visibility and loud failure checks.** Durable state lives at `/private/var/db/fseventsd-watchdog/state.json` (root-owned directory `0755`, file `0644`). `fseventsd_exporter.py` exports `fseventsd_watchdog_installed`, `fseventsd_watchdog_up` (always emitted; `0` when uninstalled, unreadable, stale past 15 minutes, `restart_pending`, two consecutive unavailable measurements, or `restart_failed`), `fseventsd_watchdog_restarts_total`, `fseventsd_watchdog_last_restart_timestamp_seconds`, `fseventsd_watchdog_rate_limited`, `fseventsd_watchdog_rate_limited_total`, `fseventsd_watchdog_restart_failures_total`, `fseventsd_watchdog_last_check_timestamp_seconds`, and `fseventsd_watchdog_threshold_bytes`. The exporter, installer and CI share the state-health rule in `fseventsd_watchdog.py`; installer and CI wait up to 75 seconds for a fresh pending restart, while the exporter reports down until completion. One unavailable measurement is tolerated; a second consecutive miss reports down even with a fresh timestamp. Four checks fail loudly if the watchdog is missing or down:
  1. `install-fseventsd-monitor.py` (unprivileged or `--check`) exits non-zero if the LaunchDaemon plist, root script (matching repo bytes), fresh `state.json`, or `fseventsd_watchdog_up == 1` on `/metrics` is missing.
  2. `install-fseventsd-watchdog.py` (invoked by `sudo install-fseventsd-monitor.py`) waits past `restart_pending` for a completed check and fails non-zero on `restart_failed` or timeout.
  3. Grafana's `mac-fseventsd-watchdog-missing` rule (`noDataState: Alerting`, `for: 5m`) fires for any Mac in the `fseventsd` scrape job where `fseventsd_watchdog_up` is `0` or absent (including an un-upgraded exporter) or `state.json` is over 900 s old, and the **Mac fseventsd** per-host table highlights missing/stale hosts as `MISSING / STALE`.
  4. `.buildkite/steps/ci-env.sh` (`macos-fseventsd-watchdog-check.sh`) checks the watchdog on Darwin CI agents before Bazel runs: once installed on a host (or with `CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1` in `/opt/homebrew/etc/buildkite-agent/hooks/environment`), any missing, stale, or failed watchdog fails the CI step closed (`exit 1`) with a Buildkite error annotation.

**What an `fseventsd` restart does to clients on these hosts.** Checked before shipping:

| Client / subsystem                                              | Uses FSEvents on these Macs?                                                                                                            | Effect of `killall fseventsd`                                                                                                                                                                                                                                                                                                            |
| --------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **NativeLink worker (`com.brianduff.nativelink`)**              | No (`worker-macos.json5` uses gRPC, `clonefile(2)`/hardlinks and its own store index)                                                   | None; in-flight and queued remote-execution actions are unaffected.                                                                                                                                                                                                                                                                      |
| **Buildkite agent (`buildkite-agent`)**                         | No (polls Buildkite HTTPS API and executes hooks/commands directly)                                                                     | None.                                                                                                                                                                                                                                                                                                                                    |
| **Bazel (`--watchfs`)**                                         | Not enabled (`.bazelrc`, `.ci.bazelrc` and `.buildkite/` do not set `--watchfs`, and CI Bazel servers exit after `--max_idle_secs=300`) | None in CI. If invoked manually with `--watchfs`, Bazel's `MacOSXFsEventsDiffAwareness` receives `kFSEventStreamEventFlagMustScanSubDirs` / dropped-history and falls back to a full stat scan rather than failing.                                                                                                                      |
| **Spotlight (`mds`, `mds_stores`, `mdworker`)**                 | Yes                                                                                                                                     | Receives a dropped-history / must-rescan event and reconciles indexed directories. Not on the CI build path; harmless.                                                                                                                                                                                                                   |
| **Time Machine (`backupd`)**                                    | Only if enabled (headless CI Macs do not rely on Time Machine)                                                                          | Next backup falls back to a deep volume scan after dropped history rather than failing.                                                                                                                                                                                                                                                  |
| **`fseventsd_exporter.py` (`com.brianduff.fseventsd-monitor`)** | Yes (`FSEventStream` on `/` and `log stream` on `com.apple.fsevents`)                                                                   | CoreServices reconnects the stream to the relaunched daemon and delivers a `must_scan_subdirs` / drop flag (counted in `fseventsd_monitor_stream_drops_total`). `log stream` filters by subsystem rather than PID and keeps following the new daemon; `fseventsd_pid` and `fseventsd_start_time_seconds` update on the next 60 s sample. |
| **`fseventsd_clients.py` (`com.brianduff.fseventsd-clients`)**  | Reads `lsmp` every 5 minutes (not yet installed across the fleet)                                                                       | At most one 5-minute run could fail if it hits the relaunch window; the previous census stays valid for 30 minutes and the next run reads the new PID. Relaunch latency is confirmed from the watchdog log during host rollout.                                                                                                          |
| **System daemons & short-lived build tools**                    | Yes (`launchd`, `logd`, `notifyd`, `Finder`, plus ephemeral CLI tools such as `node` seen in the unified log)                           | System daemons handle dropped-history events by design; ephemeral build/test processes are short-lived. `killall fseventsd` sends `SIGTERM` first so `fseventsd` flushes cleanly before exiting, escalating to `SIGKILL` only if wedged past 15 s.                                                                                       |

Nothing running on these hosts breaks on an `fseventsd` restart.

### Installing, rolling out, verifying and disabling (normal Mac setup/upgrade path)

`fseventsd/install-fseventsd-monitor.py` is the single host install and upgrade entrypoint. Run with `sudo` **once per Mac**, it installs the root LaunchDaemon (`com.brianduff.fseventsd-watchdog` via `install-fseventsd-watchdog.py`), drops privileges to `SUDO_USER` to install/update the user LaunchAgent (`com.brianduff.fseventsd-monitor`, auto-discovering the Tailscale IPv4 from `~/.local/lib/fseventsd-monitor/fseventsd-monitor.json` or `/opt/homebrew/etc/node_exporter.args`), kickstarts both jobs (immediately restarting `fseventsd` if its footprint is already above 512 MiB), and verifies `fseventsd_watchdog_up == 1` on `http://127.0.0.1:9112/metrics`.

**Order matters:** roll out the Macs **first** (step 1), and only then install `grafana/alerting/mac-fseventsd.yaml` on `headcrash` (step 2), because `mac-fseventsd-watchdog-missing` uses `noDataState: Alerting` and alerts for any Mac not yet reporting `fseventsd_watchdog_up 1`.

**1. Roll out on each of the six Mac CI/RBE hosts (`zakalwe`, `arbitrary`, `rascal`, `determinist`, `anaplian`, `skaffen`) — `sudo` once per host:**

On each host (`ssh -t <host>` for `zakalwe`, `arbitrary`, `rascal`, `determinist`, `anaplian`, `skaffen`, from an up-to-date checkout of `main` on the internal disk):

```sh
REPO=<checkout>/tools/remote-execution/fseventsd

# Optional read-only preview before changing anything:
/usr/bin/python3 "$REPO/install-fseventsd-monitor.py" --print-plan
/usr/bin/python3 "$REPO/fseventsd_watchdog.py" --dry-run --verbose

# Single sudo command per host: installs/updates com.brianduff.fseventsd-watchdog (root)
# and com.brianduff.fseventsd-monitor (logged-in user), restarts bloated fseventsd
# immediately if > 512 MiB, and verifies fseventsd_watchdog_up == 1.
sudo /usr/bin/python3 "$REPO/install-fseventsd-monitor.py"

# Enforce fail-closed CI preflight even if the plist were ever deleted on this Mac:
grep -qxF 'export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1' /opt/homebrew/etc/buildkite-agent/hooks/environment 2>/dev/null ||
  printf '\nexport CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1\n' >> /opt/homebrew/etc/buildkite-agent/hooks/environment
```

Exact per-host rollout loop from a workstation with SSH access (`ssh -t` allocates the TTY `sudo` needs once per host; replace `<checkout>` with each Mac's mono checkout path, or `scp` the `tools/remote-execution/fseventsd/` directory to `/tmp/fseventsd-rollout` first):

```sh
for host in zakalwe arbitrary rascal determinist anaplian skaffen; do
  echo "=== $host ==="
  stage=$(ssh "$host" "mktemp -d /tmp/fseventsd-rollout.XXXXXX")
  scp -r tools/remote-execution/fseventsd/. "$host:$stage/"
  ssh -t "$host" "stage='$stage';"'
    set -euo pipefail
    trap "rm -rf \"\$stage\"" EXIT
    sudo /usr/bin/python3 "$stage/install-fseventsd-monitor.py"
    /usr/bin/python3 "$stage/install-fseventsd-monitor.py" --check
    if [[ -f /opt/homebrew/etc/buildkite-agent/hooks/environment ]]; then
      grep -qxF "export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1" /opt/homebrew/etc/buildkite-agent/hooks/environment ||
        printf "\nexport CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1\n" >> /opt/homebrew/etc/buildkite-agent/hooks/environment
    fi
  '
done
```

If `--listen-address` cannot be auto-discovered on a brand-new host that does not yet have `node_exporter.args`, pass `--listen-address "$ADDRESS"` explicitly (`ADDRESS=$(sed -n 's/^--web.listen-address=\(.*\):9100$/\1/p' /opt/homebrew/etc/node_exporter.args)`). `install-fseventsd-watchdog.py` also accepts `--print-plan` or standalone `sudo` flags (`--threshold-mb`, `--clear-threshold-mb`, `--min-restart-interval-minutes`, `--check-interval-seconds`), and `install-fseventsd-monitor.py` forwards those same flags.

Verify on any Mac without root (`install-fseventsd-monitor.py --check` exits non-zero if anything is missing, drifted, or stale):

```sh
/usr/bin/python3 "$REPO/install-fseventsd-monitor.py" --check
launchctl print gui/$(id -u)/com.brianduff.fseventsd-monitor | grep -E 'state =|pid =|last exit'
sudo launchctl print system/com.brianduff.fseventsd-watchdog | grep -E 'state =|runs =|last exit'
cat /private/var/db/fseventsd-watchdog/state.json
tail -n 20 /private/var/log/fseventsd-watchdog.log
curl -s http://127.0.0.1:9112/metrics | grep -E '^fseventsd_(up|phys_footprint_bytes|monitor_stream_up|watchdog_)'
```

To temporarily disable or completely remove the watchdog on a Mac (for example while capturing a live runaway for root-cause investigation):

```sh
sudo launchctl bootout system/com.brianduff.fseventsd-watchdog
# After bootout the last state.json remains until removed. After 15 minutes the
# exporter treats it as stale: fseventsd_watchdog_up becomes 0 (firing
# mac-fseventsd-watchdog-missing) and fseventsd_watchdog_rate_limited is forced
# to 0 so the rate-limit alert does not stick.
# To stop the user exporter as well:
launchctl bootout gui/$(id -u)/com.brianduff.fseventsd-monitor
# To remove the watchdog completely (keep /usr/local/libexec/fseventsd-monitor if fseventsd_clients.py is installed):
sudo rm -f /Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist \
  /usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py \
  /usr/local/libexec/fseventsd-monitor/fseventsd-watchdog.json
sudo rm -rf /private/var/db/fseventsd-watchdog
```

**2. Prometheus and Grafana on `headcrash` (`sudo` once on `headcrash`, after all six Macs pass `--check`).** The `fseventsd` scrape job lives in `prometheus/prometheus.yml` (Mac targets follow the `node` job, covering `anaplian`, `arbitrary`, `determinist`, `rascal`, `skaffen`, and `zakalwe`). Add a Mac there and merge; Buildkite publishes ([prometheus/README.md](prometheus/README.md)). Do not copy a generated file onto `/etc/prometheus/prometheus.yml`: the next publication overwrites it. `nativelink/volume-scrape-config.py` can still prepare a reviewable job locally (`--job fseventsd --port 9112 --scrape-interval 30s --scrape-timeout 10s`); validate with `promtool check config` and add the result to `prometheus/prometheus.yml`. The Mac fseventsd dashboard is published from `grafana/dashboards/mac-fseventsd.json` to `/etc/grafana/nativelink-dashboards/` ([grafana/README.md](grafana/README.md)). Alert rules are copied onto `headcrash` after the Mac rollout:

```sh
REPO=<checkout>/tools/remote-execution
python3 "$REPO/grafana/preview-fseventsd-alerts.py" "$REPO/grafana/alerting/mac-fseventsd.yaml" http://localhost:3000
sudo install -o root -g grafana -m 640 "$REPO/grafana/alerting/mac-fseventsd.yaml" /etc/grafana/provisioning/alerting/mac-fseventsd.yaml
sudo systemctl restart grafana-server.service
```

The dashboard is picked up by the published file provider within 30 s; only the alert rules need the Grafana restart. `preview-fseventsd-alerts.py` evaluates all five rules with synthetic series through Grafana's `/api/v1/eval` and changes nothing: the footprint rule stays Normal at 233 MB and at exactly 2 GB of 16 GB and fires at 2.1 GB, 10 GB and 19 GB; the overflow rule fires for one message and not for none; the monitoring rule stays Normal when healthy and fires for a failed scrape, a missing `fseventsd` process, a sample more than 300 s old and a running `fseventsd` for which `top` gave no footprint; the watchdog-missing rule stays Normal when `fseventsd_watchdog_up == 1` with a fresh check and fires when `fseventsd_watchdog_up == 0`, when an un-upgraded exporter omits `fseventsd_watchdog_up`, when `state.json` is over 900 s old, or when the scrape fails; and the watchdog rate-limit rule stays Normal when healthy and fires whenever the watchdog is actively suppressing a restart, suppressed one in the last hour, or recorded a restart failure in the last hour.

**The alerts.** `mac-fseventsd-event-table-overflow` fires as soon as `fseventsd` logs that its event table has grown too large, and stays firing for an hour. `mac-fseventsd-footprint-high` fires when the footprint has been above 12.5% of the host's RAM for 10 minutes (2 GB on these hosts — caught only if the 512 MiB watchdog is rate-limited or broken). `mac-fseventsd-monitor-missing` fires after 5 minutes without a scrape, without an `fseventsd` process, with a sample more than 300 s old, or when `top` gave no memory footprint for a running `fseventsd`, and for a host with no data at all. `mac-fseventsd-watchdog-missing` (`noDataState: Alerting`, `for: 5m`) fires whenever any Mac in the `fseventsd` job has `fseventsd_watchdog_up == 0`, runs an older exporter that omits `fseventsd_watchdog_up`, or has a watchdog state older than 900 s. `mac-fseventsd-watchdog-rate-limited` fires immediately when the watchdog suppresses a restart because `fseventsd` breached 512 MiB again within the 30-minute cooldown (`fseventsd_watchdog_rate_limited == 1` or `increase(fseventsd_watchdog_rate_limited_total[1h]) > 0.5`) or when a restart failed (`increase(fseventsd_watchdog_restart_failures_total[1h]) > 0.5`). All five route like the hub's rules: Grafana's default receiver is `empty`, so they show in Grafana's Alerting UI and page nobody until a contact point exists.

A restart of `fseventsd` empties the footprint and discards what there was to look at. The watchdog is a mitigation while root-causing the leak remains open: if `mac-fseventsd-footprint-high`, `mac-fseventsd-event-table-overflow` or `mac-fseventsd-watchdog-rate-limited` fires, read the dashboard first (which prefixes the events came from, how the footprint grew against the event rate, watchdog restart history, and — with the root collector installed — which processes are connected) before taking manual action.

## Recovery

Start from the health line. Its problems map to these.

**`N of M workers are connected`.** On the missing Mac:

```sh
launchctl print gui/$(id -u)/com.brianduff.nativelink | grep -E 'state =|pid =|last exit'
tail -n 50 ~/Library/Logs/nativelink/nativelink.log
```

A worker that lost its connection kills what it was running before it reconnects, and waits for those actions to end without a limit. If one cannot be killed, the worker never returns: the log ends with `Worker disconnected from scheduler, reconnecting` and no later `Worker registered with scheduler`. Restart that worker. It costs nothing the hub has not already queued again:

```sh
launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink
```

**`workers were evicted for being silent …`, `the scheduler timed out … actions`.** Find which workers; the worker id starts with the Mac's name:

```sh
journalctl --unit nativelink-macos-hub.service --since -15min --output cat |
  grep -E 'Worker timed out|did not acknowledge a kill|Timing out operation'
```

If it is one Mac, the fault is on it (memory pressure, a disk, a hung action): restart its worker, or take it out of the pool with `launchctl bootout gui/$(id -u)/com.brianduff.nativelink` until it is understood. If it is every Mac, look at what they share: the hub's host (`uptime`, the disk under `NL_HUB_DATA`) and the network between them.

**`the hub did not answer a status request`, `reports a failed or stalled store`, `actions are queued … while N slots are free`.** The hub itself. First keep what happened, then restart it:

```sh
set -a
. ~/nativelink-macos-hub/hub.env
set +a
journalctl --unit nativelink-macos-hub.service --since -1h --output cat > ~/hub-$(date +%Y%m%dT%H%M).log
curl -s --connect-timeout 10 --max-time 10 http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/MAIN_SCHEDULER/workers || true
curl -s --connect-timeout 10 --max-time 10 http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/MAIN_SCHEDULER/demand || true
sudo systemctl restart nativelink-macos-hub.service
```

A restart ends every action in flight. The queue is in memory and is lost; the workers kill what they were running and reconnect within half a minute. Each CI step that was executing remotely fails with `UNAVAILABLE` and is annotated as an executor failure; retry those steps. A developer's build falls back to the Mac for the actions that were in flight. Builds that were waiting on a hub that had stopped answering are released the same way.

A hub that needed a restart to schedule again has a bug. With the saved log, open an issue upstream; that the restart worked is not the end of it.

**Taking the pool out of use** needs no merge. Remove `CI_BAZEL_REMOTE_EXECUTOR` from an agent's `environment` hook and that agent builds on itself from its next job; comment the `dev-remote-endpoint` lines out of a Mac's `~/.bazelrc`.

## Installing or updating hub files

The files in `nativelink/` are copied onto the hub by hand. `install` always writes, which changes mtime and can make systemd treat a unit as changed; a re-run whose bytes already match the host must leave the host alone. `copy_if_changed` does that: identical content is a no-op.

**Warning: the repo's `hub.json5` is for this checkout's pinned zstd binary, not merely any zstd-capable binary.** It sets `max_priority_bypass_s`, which older fork builds reject as an unknown field (`#[serde(deny_unknown_fields)]`): the copy looks fine, then the hub cannot start and `Restart=always` retries forever. The block below reads `NATIVELINK_COMMIT` from `$REPO/build-worker.sh` and installs `hub.json5` only when `nativelink --version` reports `+spinyfin.` followed by that commit's first 12 characters; otherwise it skips the file and points to the gated hub rollout. `worker-slots-exporter.py` has a separate zstd compatibility gate: any fork build (`+spinyfin.<12-char-sha>`), or during transition the legacy `zstd-at-rest.size-partitioning` and `cache-events` markers. Those legacy binaries can run the exporter but cannot parse the repo's current `hub.json5`. The large cap remains 3.4 TB from the rendered environment; NativeLink already accounts for block rounding. Install the `cache-events` binary, configuration and exporter together through the gated hub rollout. The zstd release installs them together with its binary (`nativelink/release/README.md`).

Do not restart the hub as part of a copy. A changed `hub.json5` is picked up only at the next hub start, which is a person following "Recovery". Restarting the slots exporter (not the hub) is needed only when that script's bytes changed.

```sh
copy_if_changed() {
  src=$1 dest=$2 mode=$3
  if [[ -e "$dest" ]] && cmp -s "$src" "$dest"; then
    return 0
  fi
  install -m "$mode" "$src" "$dest"
}

sudo_copy_if_changed() {
  src=$1 dest=$2 mode=$3
  if sudo test -e "$dest" && sudo cmp -s "$src" "$dest"; then
    return 0
  fi
  sudo install -m "$mode" "$src" "$dest"
}

NL=~/nativelink-macos-hub
USER_UNIT=~/.config/systemd/user
REPO=<checkout>/tools/remote-execution/nativelink

# worker-slots-exporter.py in the repo describes the zstd at-rest CAS
# (cas-zstd-* directories). A fork build (+spinyfin.<12-char-sha>) or, during
# transition, a legacy patched binary whose --version contains
# zstd-at-rest.size-partitioning and cache-events can run it. hub.json5 is
# stricter: it has settings such as max_priority_bypass_s that older fork
# builds reject, so only this checkout's pinned fork build may receive it.
hub_version="$("$NL/nativelink" --version 2>&1 || true)"
hub_commit="$(sed -n 's/^NATIVELINK_COMMIT="\([0-9a-f]\{40\}\)"$/\1/p' "$REPO/build-worker.sh")"
hub_config_compatible=0
if [[ "$hub_commit" =~ ^[0-9a-f]{40}$ ]] &&
  printf '%s\n' "$hub_version" | grep -qE "\+spinyfin\.${hub_commit:0:12}([^0-9a-f]|$)"; then
  hub_config_compatible=1
else
  echo "SKIPPING hub.json5: installed binary is not this checkout's pinned +spinyfin.${hub_commit:0:12} build (NATIVELINK_COMMIT from $REPO/build-worker.sh); use the gated hub rollout" >&2
fi
if [[ "$hub_config_compatible" == 1 ]]; then
  copy_if_changed "$REPO/hub.json5" "$NL/hub.json5" 644
fi

if printf '%s\n' "$hub_version" | grep -qE '\+spinyfin\.[0-9a-f]{12}' ||
  { printf '%s\n' "$hub_version" | grep -q 'zstd-at-rest.size-partitioning' && printf '%s\n' "$hub_version" | grep -q 'cache-events'; }; then
  hub_has_zstd=1
else
  hub_has_zstd=0
  echo "SKIPPING worker-slots-exporter.py: installed binary lacks +spinyfin.<12-char-sha> or legacy zstd-at-rest.size-partitioning + cache-events" >&2
fi
identity_changed=0
if ! [[ -e "$NL/worker_identity.py" ]] || ! cmp -s "$REPO/worker_identity.py" "$NL/worker_identity.py"; then
  identity_changed=1
fi
copy_if_changed "$REPO/hub-health.sh" "$NL/hub-health.sh" 755
copy_if_changed "$REPO/hub-textfile-metrics.sh" "$NL/hub-textfile-metrics.sh" 755
copy_if_changed "$REPO/nativelink-macos-hub-health.service" "$USER_UNIT/nativelink-macos-hub-health.service" 644
copy_if_changed "$REPO/nativelink-macos-hub-health.timer" "$USER_UNIT/nativelink-macos-hub-health.timer" 644
copy_if_changed "$REPO/nativelink-worker-slots-exporter.service" "$USER_UNIT/nativelink-worker-slots-exporter.service" 644
sudo_copy_if_changed "$REPO/nativelink-macos-hub.service" /etc/systemd/system/nativelink-macos-hub.service 644
sudo_copy_if_changed "$REPO/nativelink-hub-textfile.service" /etc/systemd/system/nativelink-hub-textfile.service 644
sudo_copy_if_changed "$REPO/nativelink-hub-textfile.timer" /etc/systemd/system/nativelink-hub-textfile.timer 644

if [[ "$hub_has_zstd" == 1 ]]; then
  exporter_changed=0
  if ! [[ -e "$NL/worker-slots-exporter.py" ]] || ! cmp -s "$REPO/worker-slots-exporter.py" "$NL/worker-slots-exporter.py"; then
    exporter_changed=1
  fi
  if ((exporter_changed)); then
    install -m 755 "$REPO/worker-slots-exporter.py" "$NL/worker-slots-exporter.py"
  fi
  if ((identity_changed)); then
    install -m 644 "$REPO/worker_identity.py" "$NL/worker_identity.py"
  fi
  # The long-running exporter imports worker_identity.py, so either file
  # changing requires a restart to load the new classification code.
  if ((exporter_changed || identity_changed)); then
    systemctl --user restart nativelink-worker-slots-exporter.service
  fi
elif ((identity_changed)); then
  # hub-health.sh reads worker_identity.py on every run even when the
  # exporter is skipped because the installed binary cannot serve zstd.
  install -m 644 "$REPO/worker_identity.py" "$NL/worker_identity.py"
fi

systemctl --user daemon-reload
sudo systemctl daemon-reload
systemctl --user enable --now nativelink-macos-hub-health.timer
systemctl --user enable --now nativelink-worker-slots-exporter.service
sudo systemctl enable --now nativelink-hub-textfile.timer

# Unified Alerting rules (dashboards and the file provider are published by
# Buildkite; see grafana/README.md). Prometheus config is published the same
# way; see prometheus/README.md. Do not copy dashboards into
# /var/lib/grafana/dashboards or hand-edit /etc/prometheus/prometheus.yml.
GRAFANA_REPO=<checkout>/tools/remote-execution/grafana
if sudo test -e /etc/grafana/provisioning/alerting/nativelink-hub.yaml &&
   sudo cmp -s "$GRAFANA_REPO/alerting/nativelink-hub.yaml" /etc/grafana/provisioning/alerting/nativelink-hub.yaml; then
  :
else
  sudo install -o root -g grafana -m 640 \
    "$GRAFANA_REPO/alerting/nativelink-hub.yaml" \
    /etc/grafana/provisioning/alerting/nativelink-hub.yaml
  sudo systemctl restart grafana-server.service
fi
```

`hub.env` is rendered from [`nativelink/release/hub.json`](nativelink/release/hub.json) and installed by the [gated hub rollout](nativelink/release/README.md#hub-config-rendered-from-the-repo) (which also syncs `/etc/grafana/provisioning/alerting/nativelink-hub.yaml`). Do not hand-edit `~/nativelink-macos-hub/hub.env` on the host; preflight fails closed if host-only keys would be dropped.

On a Mac worker the same helper applies to files that are installed unmodified (`worker-macos.json5`, `action-env.sh`). Before syncing `worker-macos.json5`, verify that the installed plist supplies its required variables, including `NL_WORKER_STORE_MAX_BYTES`; the current config uses that existing content cap and requires no separate split-cap variable. See the [owner-run rollout on each Mac](disk-budget.md#owner-run-rollout-on-each-mac) for the live settings and new-installation procedure. The launchd plist is edited after the first copy (placeholders for this Mac), so a later `cmp` against the repository file will differ; do not overwrite it from the repository.

### Updating the hub's binary

The Linux gated release includes a separately built and tested hub binary (`nativelink 1.8.6+spinyfin.c19612069f4c`), `hub.json5`, rendered `hub.env` (from `nativelink/release/hub.json`), `worker-slots-exporter.py`, and `grafana/alerting/nativelink-hub.yaml`. Approve **"Roll out NativeLink hub `<version>`?"** on a main release build to deploy them automatically through the [gated hub rollout](nativelink/release/README.md#hub-zstd-cas-rollout) (preflight diffs and disk budget, snapshot, declared one-time data-directory retirement, health/worker/probe verification, ByteStream watch window, and automatic rollback on failure; restarting the hub interrupts in-flight actions). The worker rollout gate stays independent and does not restart the hub.

### The hub unit and the host's memory

headcrash has ~61 GiB RAM (MemTotal 63900132 kB) after the iGPU frame buffer was reduced to 512 MB. Budget: hub ~8G protected (`MemoryLow=8G`, `OOMScoreAdjust=-900`, `MemorySwapMax=0`), Linux worker ≤36G (`MemoryHigh=32G`, `MemoryMax=36G`, `OOMScoreAdjust=300`), Buildkite agents ≤20G (`MemoryHigh=16G`, `MemoryMax=20G`), observability ~3G (Grafana `MemoryMax=2G`, Prometheus 4G, otelcol-contrib 1G; typical use well under the caps), remainder for the OS.

The hub is a system unit with that protection. Under the user manager it ran at `oom_score_adj` 200, and the kernel's OOM killer took it first when the Linux worker's compiles and links filled RAM. The Linux worker on the same host (`headcrash-worker/`) is capped inside its own cgroup so a burst of compiles is killed there, not the hub.

The old user unit stays at `~/.config/systemd/user/nativelink-macos-hub.service`, disabled, for rollback only: disable the system unit (`sudo systemctl disable --now nativelink-macos-hub.service`), then enable the user one as `bduff`; the system unit's header comment has the exact commands. Never enable both.

The Linux worker's files on `headcrash` install the same way (a changed file is a no-op when identical; a restart is a separate, deliberate step: see the Linux runbook, "Restarting"). Slot count is rendered from `hosts.json` and deploys through the gated NativeLink worker release. Do not copy `worker.json5` in this update: a hand copy would install the new slot count at the next worker restart, outside that gate. First-time provisioning of a host may copy `worker.json5` once; after that, slots stay in `hosts.json`.

Install `memory.conf` and run `systemctl --user daemon-reload` before the slot rollout is approved, so the 36G cap is in effect when the worker starts the new slot count.

```sh
W=$REPO/headcrash-worker
copy_if_changed "$W/nativelink-worker.service" ~/.config/systemd/user/nativelink-worker.service 644
mkdir -p ~/.config/systemd/user/nativelink-worker.service.d
copy_if_changed "$W/nativelink-worker.service.d/60-v1.8.conf" ~/.config/systemd/user/nativelink-worker.service.d/60-v1.8.conf 644
copy_if_changed "$W/nativelink-worker.service.d/memory.conf" ~/.config/systemd/user/nativelink-worker.service.d/memory.conf 644
systemctl --user daemon-reload
```

Host-only systemd drop-ins for headcrash system units live under `headcrash-worker/host/` as `/etc/systemd/system/<unit>.service.d/50-coordinator.conf`. Diff each repo drop-in against the live file before copying (`sudo diff -u <live> <repo>`), and stop if the live file has settings the repo lacks. Copy them, then `sudo systemctl daemon-reload`. Restarting each unit is a separate, deliberate step.

```sh
HOST=$W/host
sudo mkdir -p /etc/systemd/system/buildkite-agent.service.d
sudo mkdir -p /etc/systemd/system/grafana-server.service.d
sudo mkdir -p /etc/systemd/system/prometheus.service.d
sudo mkdir -p /etc/systemd/system/otelcol-contrib.service.d
sudo_copy_if_changed "$HOST/buildkite-agent.service.d/50-coordinator.conf" /etc/systemd/system/buildkite-agent.service.d/50-coordinator.conf 644
sudo_copy_if_changed "$HOST/grafana-server.service.d/50-coordinator.conf" /etc/systemd/system/grafana-server.service.d/50-coordinator.conf 644
sudo_copy_if_changed "$HOST/prometheus.service.d/50-coordinator.conf" /etc/systemd/system/prometheus.service.d/50-coordinator.conf 644
sudo_copy_if_changed "$HOST/otelcol-contrib.service.d/50-coordinator.conf" /etc/systemd/system/otelcol-contrib.service.d/50-coordinator.conf 644
sudo systemctl daemon-reload
```

Swap on `headcrash` is two files, both in `/etc/fstab` with the default priority: `/swap.img` (8G) and `/swap2.img` (24G), root-owned, mode 0600, 32G in all. The hub never uses it (`MemorySwapMax=0`); it is there for the worker's actions and the rest of the host. The repository provisions no host settings, so this is the record. To recreate it on a new host (idempotent: each file is made only when missing, an existing non-swap file fails with a repair instruction rather than being registered, and `/etc/fstab` is updated only after `swapon` succeeds):

```sh
add_swap() {
  local file=$1 size=$2
  if sudo test -e "$file"; then
    if [ "$(sudo blkid -p -o value -s TYPE "$file" 2>/dev/null)" != swap ]; then
      echo "error: $file exists but is not a valid swap file; inspect and remove it (sudo rm -- '$file') before re-running" >&2
      return 1
    fi
  else
    sudo fallocate -l "$size" "$file" || return 1
    sudo chmod 600 "$file" || return 1
    sudo mkswap "$file" || return 1
  fi
  swapon --show=NAME --noheadings | grep -qxF "$file" || sudo swapon "$file" || return 1
  awk -v f="$file" '$1 == f { found = 1 } END { exit !found }' /etc/fstab ||
    echo "$file none swap sw 0 0" | sudo tee -a /etc/fstab >/dev/null || return 1
}
add_swap /swap.img 8G && add_swap /swap2.img 24G
```

## Cutover

From NativeLink 1.6.6 with the hub on `zakalwe` to 1.8.6 with the hub on the Linux host. Everything moves in one window, because the hub and the workers have to change together. The stores start empty: 1.7.0 changed the on-disk layout of a store one way, and starting clean on the new host avoids converting anything. The first builds afterwards are cold.

**1. Build the worker binary**, on any of the Macs, ahead of time:

Configure the same Developer ID identity and Team ID as Boss first; [signing setup and installation](nativelink/macos-worker-signing.md) are required for Mac builds and every later upgrade. A signing failure never publishes an unsigned replacement.

```sh
tools/remote-execution/nativelink/build-worker.sh --src ~/nativelink-src --out ~/nativelink-1.8.6
```

It fetches the pinned fork commit, runs the role tests and prints the binary's sha256. Copy `~/nativelink-1.8.6/nativelink` to every Mac as `~/nativelink/nativelink-1.8.6` and check the digest there. Leave the running `~/nativelink/nativelink` alone for now.

**2. Set up the hub**, on the Linux host, ahead of time. It has no clients until step 5.

```sh
mkdir -p ~/nativelink-macos-hub && cd ~/nativelink-macos-hub
# the release tarball named under "Version and fork changes"; check its sha256 before unpacking
tar xzf nativelink-1.8.6-x86_64-unknown-linux-musl.tar.gz nativelink   # since 2026-11-23 the hub runs its custom build instead ("Updating the hub's binary")
# copy_if_changed: identical content is a no-op (see "Installing or updating hub files")
REPO=<checkout>/tools/remote-execution/nativelink
copy_if_changed() {
  src=$1 dest=$2 mode=$3
  if [[ -e "$dest" ]] && cmp -s "$src" "$dest"; then
    return 0
  fi
  install -m "$mode" "$src" "$dest"
}
# worker-slots-exporter.py needs a fork build (+spinyfin.<12-char-sha>) or,
# during transition, the legacy patched binary with
# zstd-at-rest.size-partitioning and cache-events. hub.json5 needs the exact
# fork build this checkout pins: older fork builds reject its newer scheduler
# settings, and the upstream tarball above cannot parse it either. Install the
# config through the gated hub rollout (nativelink/release/README.md).
hub_version="$(./nativelink --version 2>&1 || true)"
hub_commit="$(sed -n 's/^NATIVELINK_COMMIT="\([0-9a-f]\{40\}\)"$/\1/p' "$REPO/build-worker.sh")"
hub_config_compatible=0
if [[ "$hub_commit" =~ ^[0-9a-f]{40}$ ]] &&
  printf '%s\n' "$hub_version" | grep -qE "\+spinyfin\.${hub_commit:0:12}([^0-9a-f]|$)"; then
  hub_config_compatible=1
else
  echo "hub.json5 NOT installed: binary is not this checkout's pinned +spinyfin.${hub_commit:0:12} build (NATIVELINK_COMMIT from $REPO/build-worker.sh); use the gated hub rollout" >&2
fi
if [[ "$hub_config_compatible" == 1 ]]; then
  copy_if_changed "$REPO/hub.json5" hub.json5 644
fi

if printf '%s\n' "$hub_version" | grep -qE '\+spinyfin\.[0-9a-f]{12}' ||
  { printf '%s\n' "$hub_version" | grep -q 'zstd-at-rest.size-partitioning' && printf '%s\n' "$hub_version" | grep -q 'cache-events'; }; then
  copy_if_changed "$REPO/worker-slots-exporter.py" worker-slots-exporter.py 755
  copy_if_changed "$REPO/worker_identity.py" worker_identity.py 644
else
  echo "worker-slots-exporter.py NOT installed: binary lacks +spinyfin.<12-char-sha> or legacy zstd-at-rest.size-partitioning + cache-events" >&2
fi
copy_if_changed "$REPO/worker_identity.py" worker_identity.py 644
copy_if_changed "$REPO/hub-health.sh" hub-health.sh 755
copy_if_changed "$REPO/hub-textfile-metrics.sh" hub-textfile-metrics.sh 755
copy_if_changed "$REPO/nativelink-macos-hub-health.service" ~/.config/systemd/user/nativelink-macos-hub-health.service 644
copy_if_changed "$REPO/nativelink-macos-hub-health.timer" ~/.config/systemd/user/nativelink-macos-hub-health.timer 644
copy_if_changed "$REPO/nativelink-worker-slots-exporter.service" ~/.config/systemd/user/nativelink-worker-slots-exporter.service 644
```

The hub itself and the restart-state exporter are system units (the exporter writes to node_exporter's textfile directory, which is root-owned; the hub runs as `bduff` with an OOM score and memory protection a user manager cannot give it). The health timer and the slots exporter stay user units:

```sh
sudo_copy_if_changed() {
  src=$1 dest=$2 mode=$3
  if sudo test -e "$dest" && sudo cmp -s "$src" "$dest"; then
    return 0
  fi
  sudo install -m "$mode" "$src" "$dest"
}
sudo_copy_if_changed "$REPO/nativelink-macos-hub.service" /etc/systemd/system/nativelink-macos-hub.service 644
sudo_copy_if_changed "$REPO/nativelink-hub-textfile.service" /etc/systemd/system/nativelink-hub-textfile.service 644
sudo_copy_if_changed "$REPO/nativelink-hub-textfile.timer" /etc/systemd/system/nativelink-hub-textfile.timer 644
```

For initial bootstrap before the first gated hub rollout, seed `~/nativelink-macos-hub/hub.env` matching [`nativelink/release/hub.json`](nativelink/release/hub.json) (afterward, `hub.env` is rendered from `release/hub.json` and deployed by the gated hub rollout, which fails closed in preflight if unmanaged host-only keys exist):

```sh
NL_HUB_DATA=<a directory on /mnt/cache>
NL_HUB_CAS_LARGE_MAX_BYTES=3400000000000
NL_HUB_CLIENT_LISTEN=<address>:50051
NL_HUB_WORKER_LISTEN=<address>:50061
NL_HUB_ADMIN_LISTEN=127.0.0.1:50071
NL_HEALTH_EXPECTED_WORKERS=<the number of workers, macOS and Linux>
```

Then:

```sh
loginctl enable-linger "$USER"
systemctl --user daemon-reload
sudo systemctl daemon-reload
sudo systemctl enable --now nativelink-macos-hub.service
systemctl --user enable --now nativelink-worker-slots-exporter.service
sudo systemctl enable --now nativelink-hub-textfile.timer
journalctl --unit nativelink-macos-hub.service --output cat | head     # "Ready, listening on …" three times
curl -s --connect-timeout 10 --max-time 10 -o /dev/null -w '%{http_code}\n' http://<address>:50051/status         # 200
```

A variable missing from `hub.env` fails the start with an error that names it.

**3. Stop new work.** Pause the Mac agents (`bk agent pause <agent-id> --timeout-in-minutes 60`, as in the Linux runbook's "Safe maintenance procedure") and wait for running jobs to end. Developers' in-flight builds fail when the old hub goes (they run on the Mac only with `--config=local-fallback`).

**4. Switch each worker.** On each Mac:

```sh
launchctl bootout gui/$(id -u)/com.brianduff.nativelink
REPO=<checkout>/tools/remote-execution/nativelink
export BOSS_DEVELOPER_TEAM_ID=<the same ten-character team as Boss>
bash "$REPO/install-macos-worker.sh" "$HOME/nativelink/nativelink-1.8.6"
cd ~/nativelink
./nativelink --version                                    # nativelink 1.8.6+spinyfin.c19612069f4c
copy_if_changed() {
  src=$1 dest=$2 mode=$3
  if [[ -e "$dest" ]] && cmp -s "$src" "$dest"; then
    return 0
  fi
  install -m "$mode" "$src" "$dest"
}
copy_if_changed "$REPO/worker-macos.json5" worker-macos.json5 644
copy_if_changed "$REPO/action-env.sh" action-env.sh 755
cp ~/Library/LaunchAgents/com.brianduff.nativelink.plist com.brianduff.nativelink.plist.1.6.6
# The plist is edited after this copy (placeholders for this Mac); later updates
# must not overwrite it from the repository.
install -m 644 "$REPO/com.brianduff.nativelink.plist" ~/Library/LaunchAgents/
```

Edit the placeholders in the installed plist: `USER_HOME`, `WORKER_NAME`, `HUB_HOST` (and the ports, if the hub's are not 50051 and 50061). Before starting it, use [the disk-budget renderer](disk-budget.md#owner-run-rollout-on-each-mac) to enforce this host's content cap. Set `NL_WORKER_SLOTS` by hand from the host table before rendering; the renderer preserves it. `NL_WORKER_DATA` is a new directory, `~/nativelink/v1.8`, so the 1.6.6 store in `~/nativelink/data` is untouched and a rollback finds it as it left it. Then:

```sh
plutil -lint ~/Library/LaunchAgents/com.brianduff.nativelink.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.brianduff.nativelink.plist
grep 'Worker registered with scheduler' ~/Library/Logs/nativelink/nativelink.log | tail -1
```

At the Mac's screen, grant the new signed identity Developer Tools, Local Network and the required disk access as described in the [signed-worker runbook](nativelink/macos-worker-signing.md). Until Local Network is allowed the worker cannot reach the hub and never registers. Keep the signing team, identifier and installed path stable on upgrades. On anaplian (macOS 27.2.1) a throwaway three-way probe recorded `PREMISE_FALSE`: a system LaunchDaemon with `UserName=brianduff` still received EHOSTUNREACH, and only a root daemon connected. The per-Mac GUI Local Network grant therefore remains required for a new signing identity.

`zakalwe` is the same, with one more decision: its old process was the hub as well, and its job is `rbe.json5`, not a worker config. Booting it out stops the old hub, which is step 5. Bring it back as a worker with the plist from this directory, or leave it out.

**5. Check the pool, then point the clients at it.** On the hub:

```sh
set -a
. ~/nativelink-macos-hub/hub.env
set +a
curl -s --connect-timeout 10 --max-time 10 http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/MAIN_SCHEDULER/workers | grep -o '"id":"[a-z]*' | sort
systemctl --user enable --now nativelink-macos-hub-health.timer
~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service      # healthy: 6/6 workers …
```

Change `CI_BAZEL_REMOTE_EXECUTOR` in each Mac agent's `environment` hook, and the three `dev-remote-endpoint` lines in each developer's `~/.bazelrc`, to the new hub's client address.

**6. Prove it before the agents come back.** From a checkout of `main` on a Mac that points at the new hub:

```sh
bazel test //tools/test-sandbox/... --nocache_test_results     # the gate in tools/test-sandbox/README.md
bazel build //tools/boss/engine/core:engine                    # Rust compiles on the workers
```

The summary must report the actions as `remote`, and no worker's log may contain `Library not loaded` or `clonefile unavailable for executables`. Then run `bazel build //... && bazel test //...` once to fill the cache, so that the first CI steps do not start cold against a 60-minute limit, and resume the agents (`bk agent resume <agent-id>`).

A checkout that built against the old hub may log `Lost inputs no longer available remotely` on its first build: it remembers outputs that only the old cache had. Bazel starts the build again by itself and re-runs those actions.

**Rolling back.** Boot the worker out and install a previously verified, signed compatible binary through `install-macos-worker.sh`, then restore its saved plist and bootstrap it. Never restore an unsigned/ad-hoc binary over the signed worker. Do not start a 1.6.6 binary on a `v1.8` store or the 1.8.6 hub's stores: it cannot read them.

## Not covered here

- **Per-host Linux worker configuration.** The Linux workers register with this hub and run the Linux build from `build-worker.sh`. Most worker configs, action sandboxes and systemd units are installed per host and described in `.buildkite/linux-agents-runbook.md`, "Remote execution workers". The copies kept here are `nativelink/headcrash-worker/` and the sandbox sync/status files listed above; `tests/config_test.sh` checks repository files, not the installed configuration on each host. The health check counts workers of both operating systems together: it reports a missing worker, and does not say which pool is short.
- **A per-RPC deadline in the Bazel client** (`--remote_grpc_service_config` in Bazel 9.3 or later). That would fail the Execute call itself so a developer build would stop (or run on the Mac only with `--config=local-fallback`). The status watchdog is the bound on Bazel 9.1.
