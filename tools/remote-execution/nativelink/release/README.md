# NativeLink releases

The mono Buildkite pipeline builds the pinned, patched worker and hub binaries with [`build-worker.sh`](../build-worker.sh) on macOS arm64 and Linux x86_64. Mac signing and install-time verification reuse the Developer ID tooling introduced in [mono#4383](https://github.com/spinyfin/mono/pull/4383). Worker rollouts and hub rollouts have separate Buildkite approval gates and deploy jobs so either can be approved independently; a worker rollout never restarts the hub, and a hub rollout never touches worker binaries.

## Hub zstd CAS rollout

The Linux release job builds and tests `nativelink 1.8.6+compressed-restart.duration-buckets.zstd-at-rest.size-partitioning.compressed-flow.shard-wire.grpc-wire` and packs `hub/nativelink`, `hub/hub.json5`, the rendered `hub/hub.env`, `hub/worker-slots-exporter.py`, `hub/nativelink-hub-alerts.yaml`, and `hub.json` into the checksummed `linux-x86_64.tar.gz` bundle. The independent approval block **"Roll out NativeLink hub `<version>`?"** gates `nativelink-hub-deploy`, which deploys those verified files to `headcrash` via `controller.py deploy-hub` and `hub_install.py`. Never install the worker binary as the hub.

**Restarting the hub interrupts in-flight remote actions.** Unlike worker rollouts, the hub cannot drain itself before restarting: stopping `nativelink-macos-hub.service` ends every in-flight remote action, workers abort active work and reconnect within ~30s, and affected CI steps fail with `UNAVAILABLE` and can be retried. The Buildkite approval prompt and deploy log print this notice before stopping anything. When the running hub process, `hub.json5`, and rendered `hub.env` already match the release bundle byte-for-byte and no declared data-directory retirement exists on disk, the deploy skips the hub restart (restarting only the user exporter if `worker-slots-exporter.py` changed) so re-running the same version is a clean no-op.

The [pinned zstd series](../patches/zstd-at-rest.md) and [partition forwarding patch](../patches/size-partitioning-wire.md) retain compressed frames on complete compressed reads. `CAS_MAIN_STORE` partitions by **uncompressed digest size**: below 1 MiB goes to the small store, exactly 1 MiB and above to the large store. Each partition is a zstd store over its own filesystem store. Upload recompression stays disabled; identity uploads encode once at level 3. Client/worker compression flags and worker slots are unchanged. The AC retains its path and completeness checking, with its cap at 20 GB.

### Hub config rendered from the repo

Headcrash's hub settings live in [`hub.json`](hub.json) alongside `hosts.json`. Packing renders `hub/hub.env` directly from `hub.json` and verifies it supplies every `${NL_...}` variable expanded by `hub.json5`; do not hand-edit `~/nativelink-macos-hub/hub.env` on the host. Declared production values:

- `NL_HUB_DATA=/mnt/cache/nativelink`
- `NL_HUB_CAS_LARGE_MAX_BYTES=3400000000000` (3.4 TB, replacing `NL_HUB_CAS_MAX_BYTES`)
- `NL_HUB_CLIENT_LISTEN=0.0.0.0:50051`, `NL_HUB_WORKER_LISTEN=0.0.0.0:50061`, `NL_HUB_ADMIN_LISTEN=127.0.0.1:50071`
- `NL_HEALTH_EXPECTED_WORKERS=13`

### Headcrash disk preflight

`NL_HUB_DATA` lives on headcrash's `/mnt/cache` ext4 filesystem (`3,936,818,806,784` bytes, separate from the worker cache on `/mnt/ssd`, where `hosts.json` separately caps headcrash's worker at 150 GB under `/mnt/ssd/nativelink-linux-worker/v1.8` with 16 slots). Before stopping the hub, `hub_install.py preflight` runs automatically and fails closed on any mismatch:

1. **Installed-vs-new diffs:** prints binary version and SHA-256 diff (`nativelink --version`), unified diffs of `hub.json5`, rendered `hub.env`, `worker-slots-exporter.py`, and `nativelink-hub-alerts.yaml`, plus non-interactive `sudo -n systemctl` and journal access checks.
2. **Declared data-directory retirements:** prints every pending `data_retirements` entry from `hub.json` (each resolved path under `NL_HUB_DATA`, its current size if present, or `ABSENT (no-op)` if already removed).
3. **Disk budget check:** verifies `max(small_cap, existing_small) + max(large_cap, existing_large) + max(ac_cap, existing_ac) + staging_reserve + same_fs_worker_reserve + other_usage <= 95%` of the filesystem, counting existing managed stores once and crediting any existing directories scheduled for deletion as freed. Small CAS is 300 GB, large CAS is `NL_HUB_CAS_LARGE_MAX_BYTES` (3.4 TB), AC is 20 GB, and staging reserve is 4 GiB across both zstd leaves (four 512 MiB staged uploads per leaf). Different mount names alone are not trusted: `hub_install.py` checks `st_dev` against headcrash's worker store path and reserves worker cap growth automatically if they ever share a filesystem.

### Declared one-time data-directory retirement

`hub.json` supports a `data_retirements` list of named one-time directory removals (`id` + single-component relative `paths` strictly under `NL_HUB_DATA`). Preflight prints every pending path, refuses symlinks or paths escaping `NL_HUB_DATA`, and by default rejects paths belonging to active `hub.json5` stores unless `allow_active_reset: true` is explicitly set. After stopping the hub and before starting the new build, `hub_install.py` deletes each declared path if present and treats already-absent paths as a no-op. Once the deploy commits, the retirement `id` is recorded in `~/nativelink-macos-hub/hub-release-state.json` under `applied_retirements` so future rollouts never re-run it. `ac-content` is kept unless explicitly declared.

### Validate the candidate before review

Whoever implements a hub change, including an agent, must exercise the candidate against an isolated side-by-side hub (alternate ports such as `51051`, `51061`, `127.0.0.1:51071`, and a fresh temporary `NL_HUB_DATA` outside `/mnt/cache/nativelink`) and run the release test suite (`bazel test //tools/remote-execution:release_test`) before requesting review. Building and running an isolated candidate never touches live production files, ports, or `nativelink-macos-hub.service`; live deployment happens only when the repo owner approves **"Roll out NativeLink hub `<version>`?"** on a main release build.

**Require the Linux release's runtime regression results before approving a hub rollout.** The macOS development environment cannot prepare the Linux-only hub recipe (`build-worker.sh --role hub --prepare-only` fails with `no patch applies to a hub on Darwin`). `nativelink-build-linux` gates the hub approval step on `//nativelink-service:integration_tests/bytestream_server_test_test` (including `hub_compressed_bytestream_round_trip`), `//nativelink-store:integration_tests/zstd_store_test_test`, `//nativelink-store:integration_tests/size_partitioning_store_test_test`, and `//nativelink-util:integration_tests/store_trait_test_test`. The [compressed upload regression](../patches/compressed-upload-flow-control.md) exercises concurrent HTTP/2 writes and compressed/identity read-back through the actual hub store configuration.

### Gated hub install, verification watch window, and automatic rollback

Approving **"Roll out NativeLink hub `<version>`?"** runs `nativelink-hub-deploy` on headcrash's `nativelink-grafana` queue (`controller.py deploy-hub`, sharing `fleet.lock` and cross-fencing against `pending.json` / `hub-pending.json`):

1. **Stage & preflight:** verifies the `linux-x86_64.tar.gz` archive and manifest, stages it under `~/nativelink-macos-hub/releases/<version>`, records the approved release for version-drift tracking, and runs `hub_install.py preflight` before writing `hub-pending.json` or stopping anything.
2. **Snapshot & install:** snapshots the currently installed `nativelink`, `hub.json5`, `hub.env`, and `worker-slots-exporter.py` with SHA-256 digests into `~/nativelink-macos-hub/release-snapshots/<ns>/`, persists the `pending` fence, stops `nativelink-macos-hub.service`, applies any pending declared `data_retirements`, installs all four files atomically with post-write SHA-256 checks, starts `nativelink-macos-hub.service`, and restarts `nativelink-worker-slots-exporter.service`.
3. **Health, probe, and ByteStream watch window:** waits for `/status` HTTP 200 with a stable `MainPID`, waits for every pre-restart connected worker to re-register, runs `release-probe` against loopback on a connected Linux and macOS worker, and then holds a watch window under live traffic (`watch_window_seconds`, default 300s). During the watch window it tails the hub's JSON journal since start and fails immediately on any hub crash/restart, persistent `/status` failure, worker drop, or ByteStream error of the classes seen on 2026-12-11 (`Error receiving first message in stream`, `Compressed upload idle timeout`, `Expected WriteRequest struct`, `Zstd decode failed in zstd store staging`, or ByteStream deadline expiry; cold-cache `NotFound` misses are ignored).
4. **Automatic rollback on failure:** if any post-stop step fails, `hub_install.py` prints the exact ByteStream error counts and sample lines, verifies and restores the saved binary, `hub.json5`, `hub.env`, and `worker-slots-exporter.py` together, restarts the hub and exporter, verifies `/status` and worker re-registration, clears the pending fence, and exits `75` so the Buildkite job fails loudly. When a rollout retired CAS directories before failing, rollback restores the previous binary and config on a cold cache.
5. **Post-commit:** records the committed release and `applied_retirements` in `~/nativelink-macos-hub/hub-release-state.json`, updates `/etc/grafana/provisioning/alerting/nativelink-hub.yaml` (restarting `grafana-server.service` and checking `/api/health` only if its bytes changed), and cleans up superseded hub releases/snapshots while retaining the current and previous versions.

The exporter watches both zstd partitions and sums their caps and physical content scans. Its insertion/eviction counters count logical digest bytes, not compressed disk growth. Counters, physical scans, and retention metrics also expose `partition="small"` and `partition="large"` series; use the small partition's oldest-entry-age series to measure small-blob survival. Unlabelled series retain aggregate values for existing dashboards; avoid summing those together with the partition series.

### Version-drift alerting

Every `main` Linux release build automatically runs `nativelink-record-release` to publish `~/nativelink-macos-hub/release-latest-built.json` on headcrash, and every approved worker or hub rollout updates `release-latest-approved.json` (both monotonic by build number). `worker-slots-exporter.py` inspects the running hub process (`/proc/<MainPID>/exe --version` and SHA-256 matched against `hub-release-state.json`) and exports `nativelink_hub_version_info`, `nativelink_hub_running_release_build_number`, `nativelink_hub_latest_built_release_build_number`, `nativelink_hub_latest_approved_release_build_number`, `nativelink_hub_version_behind_approved`, and `nativelink_hub_version_behind_built` to Prometheus (`job="nativelink-pool"`). The **Hub release version & drift** panel on NativeLink Overview and the **`nl-hub-version-drift`** Grafana alert rule (`grafana/alerting/nativelink-hub.yaml`) fire whenever the running hub lags behind the newest approved release for more than 6 hours or behind the latest main release build for more than 24 hours.

## Unique Mach-O UUID for the signed Mac worker

macOS Local Network privacy resolves a blocked flow by the main executable's LC_UUID **before** the process's own signing identifier. [TN3179](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy) warns that a main executable with no UUID, or one that shares a UUID with another program, makes that lookup behave unpredictably. Code signing does not change LC_UUID ([TN3178](https://developer.apple.com/documentation/technotes/tn3178-checking-for-and-resolving-build-uuid-problems): the signature covers the build UUID). Re-signing the same Mach-O the ad-hoc worker already runs therefore keeps the unsigned UUID, and Allow is stored under the ad-hoc identity.

The Darwin release build links a small `__DATA,__nlsign` section containing the stable tool identifier `com.brianduff.nativelink` and `BOSS_DEVELOPER_TEAM_ID` into the Developer ID variant only. Those bytes are a pure function of the signing inputs, so the signed LC_UUID differs from any unsigned/ad-hoc build of the same source and stays Bazel-cacheable. The identifier and designated requirement stay fixed, so one Local Network grant covers later signed releases.

`build-worker.sh` fails the release if the signed artifact has no LC_UUID or if that UUID matches the unsigned binary produced in the same build. The installer fails if the signed UUID matches a currently deployed unsigned/ad-hoc worker it knows about (the live bootstrap baseline or a recorded unsigned snapshot).

## Enable deployment

**Merging enables release selection and builds; live deployment stays behind the Buildkite block. The repo owner must provision deployment credentials before approving the first rollout.**

The controller uses the existing `nativelink-grafana` queue on headcrash, which runs under the dedicated `nativelink-publisher` account ([Grafana publishing](../../grafana/README.md#one-time-enablement-on-headcrash)). The controller enforces both the `headcrash` hostname and the `nativelink-publisher` login account (with matching `HOME`) before touching `~nativelink-publisher/nativelink-release/fleet.lock` or `pending.json`, so every CI deploy and manual recovery shares one fleet-wide lock and durable fence. Host-pinned Buildkite jobs would run under the wrong account on Linux (`buildkite-agent`, while workers belong to `bduff`), and separate jobs would need an additional fleet coordinator to handle cancellation and partial rollouts. SSH runs the existing unprivileged launchd/systemd user services directly.

Required setup:

1. Give the `nativelink-publisher` account on headcrash Python 3.9 or newer, OpenSSH, and a writable `~nativelink-publisher/nativelink-release` directory. Keep that directory across checkouts and agent restarts. The Linux builder must use x86_64 Ubuntu 26.04, matching the inventoried workers' libc; the Mac builder uses the existing `macos-arm64` queue and matching Xcode. Builders need the same Git/Bazel prerequisites as `build-worker.sh`.
2. Keep the existing signing secrets available to the Mac build step: `BOSS_DEVELOPER_ID_P12_BASE64`, `BOSS_DEVELOPER_ID_P12_PASSWORD`, `BOSS_DEVELOPER_ID_APPLICATION`, and `BOSS_DEVELOPER_TEAM_ID`. See [Boss signing](../../../boss/docs/boss-app-signing.md). No certificate or private key belongs in this directory.
3. Add Buildkite secrets `NATIVELINK_DEPLOY_SSH_KEY` (an OpenSSH private key) and `NATIVELINK_DEPLOY_KNOWN_HOSTS` (the independently verified host-key entries for every name in `hosts.json`). Authorize that key for `brianduff` on the Macs and `bduff` on Linux, including headcrash itself. Limit access to the trusted main deployment step. The controller uses strict host-key verification; it never learns host keys during deployment. Do not use an unverified `ssh-keyscan` result as the trust root.
4. Permit remote SSH forwarding of loopback ports 19781 and 19782 on each worker. Each serial SSH command forwards those ports to headcrash's loopback NativeLink admin port 50071 and client port 50051 respectively. The admin API is not exposed on the network. The health client uses loopback, but the signed worker itself connects over the LAN to `rbe.local:50051` and `:50061` and needs its own Local Network grant on every Mac. A port conflict fails before the installer starts. No root or sudo is used.
5. Keep the stable `~/nativelink/nativelink` executable path on each Mac. If a Mac is still running an unsigned or ad-hoc signed worker at that path, the first rollout deploys the signed release and records that existing installation (binary, config, and checksums) as a one-time bootstrap rollback target; once a signed release is healthy, the bootstrap target is retired and normal signed-to-signed rollback rules apply. For hosts whose store is on an external disk, complete the one-time [macOS disk-access grant](../macos-worker-signing.md#one-time-grant-and-action-responsibility) on that Mac. Complete the [one-time Local Network grant](#one-time-local-network-grant) and the [Developer Tools grant](#developer-tools-grant-check) on every Mac too. Deployment does not grant macOS privacy permissions or move zakalwe's store.
6. Confirm every listed host in `hosts.json` is online, reachable over SSH, matches its declared settings, and is registered with the scheduler. On Linux workers, ensure `nativelink-worker.service` (including any resource-limit drop-ins) and an executable `~/nativelink/action-sandbox.sh` are installed; if automatic sandbox sync and drift reporting are enabled on the host, those use the `nativelink-sandbox-sync.service`, `nativelink-sandbox-sync.timer`, and `nativelink-sandbox-status.service` user units described in [the Linux agents runbook](../../../../.buildkite/linux-agents-runbook.md#automatic-linux-sandbox-sync-and-drift-reporting) (not required by the release installer itself). The rollout changes only the worker executable/config and a final `90-release.conf` `ExecStart` drop-in; it preserves resource-limit drop-ins and the separately maintained sandbox.

`hosts.json` lists the full fleet of eight Macs (`anaplian`, `skaffen`, `arbitrary`, `determinist`, `rascal`, `zakalwe`, `gravitas`, `killingtime`) and four Linux workers (`empiricist`, `zoologist`, `diziet`, `headcrash`), using each host's live slot count and store cap (`20` slots on `empiricist`, `3` on `zoologist`, `2` slots and a `150` GB cap at `~/nativelink/worker-v1.8` on `diziet`). Preflight requires every inventoried host to be reachable over SSH, match its declared `hosts.json` settings against its live plist/config, and be registered with the scheduler with no missing, extra, duplicate, or draining workers before any drain or rollout begins.

## One-time Local Network grant

Build and approve a signed release containing the `local-network` build marker and embedded `macos-worker-info.plist`. The controller stages and verifies the immutable Buildkite bundle on each Mac at `~/nativelink/releases/<build-number>-<40-character-commit>/` before preflight. A denied preflight leaves those staged files in place and leaves production workers running. Use that exact directory from the failure log; the helper executes its `nativelink`, after checking the manifest, Developer ID signature against the expected team, embedded identity/usage description and UUID. An older staged binary without the metadata or `--tcp-probe` fails explicitly; build a new release rather than substituting a probe with a different identity. The [anaplian observations and A/B procedure](../macos-worker-signing.md#embedded-metadata-and-unresolved-grant-persistence) explain why an enabled permission toggle alone is not proof of access.

From a trusted checkout on your workstation, while viewing the target Mac locally or through Screen Sharing, run (substitute the actual version and credential paths):

```sh
python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py grant-local-network \
  --host anaplian --release /Users/brianduff/nativelink/releases/<build-number>-<40-character-commit> \
  --identity /absolute/nativelink-key --known-hosts /absolute/nativelink-known-hosts \
  --team 6ZYE3S7J62
```

The Mac must have the worker user logged into its graphical session (`gui/501` on this fleet). No sudo is needed. SSH retains strict host-key verification. The direct SSH command printed by a failed preflight uses the workstation's configured key and pinned known hosts, not the controller's temporary credential files; use the command above when explicit credential paths are needed. Unlike deploy/rollback, this command runs from a workstation and does not open the controller fleet lock or change its pending fence. It takes the existing per-host release lock to exclude a concurrent install.

The terminal says **Click Allow on <host>'s screen**. Allow Local Network access for `nativelink`; if previously denied, enable it in System Settings → Privacy & Security → Local Network. Each probe retries connections about once a second for at least 15 seconds before reporting denial, keeping its process alive so macOS can resolve its identity. After a denied probe, the helper waits for Enter before starting a fresh verification process. If the first connection already works, it still verifies a second, fresh LaunchAgent. It reports success only when the signed executable opens the TCP connection; a second denial, timeout, unsupported probe option, missing graphical session, or cleanup failure exits nonzero. Connectivity failures can also mean DNS, routing or hub availability problems; the grant is not a remedy for those. If Allow creates more enabled entries but connections remain denied, retain the failure output and follow the identity-comparison procedure; do not repeatedly approve a rollout or assume the grant succeeded.

Before prompting, the helper compares all candidate LC_UUIDs against other Mach-O files named `nativelink` across the candidate, worker, home (pruning macOS TCC-protected directories such as `Library`, `Desktop`, `Documents`, and `Downloads`), `/usr/local`, `/opt/homebrew`, `/Applications`, `/private/tmp`, and `/private/var/tmp` roots, and rejects shared UUIDs with different or unsigned signing identifiers. Unexpected read errors inside those scanned roots remain a hard failure. After Allow, it reads `/Library/Preferences/com.apple.networkextension.plist` and requires an enabled rule for exactly `com.brianduff.nativelink`. If only a stale identifier such as `nativelink` is present, remove the stale rows in System Settings → Privacy & Security → Local Network and rerun with a signed release whose UUID is unique. Connection success alone does not pass this check.

The temporary label is `com.brianduff.nativelink.network-check.<unique-id>` in the same user GUI domain as the production LaunchAgent. It launches the signed candidate directly, with no worker configuration, scheduler registration, action slots or stores. The probe has a 15-second retry window with one-second connect deadlines; the helper allows 40 seconds for launch and completion. The helper waits for that job to finish, boots out only its unique label, confirms it has unloaded, and removes its private plist/log directory, including on Ctrl-C, HUP and TERM. If unload fails, it reports the error and retains the files for diagnosis. Neither the production label nor its binary/config is changed. SIGKILL or host power loss cannot run cleanup; a leftover probe has no KeepAlive and its connection is bounded.

Repeat on each Mac that fails preflight, then rerun the approved deploy job. A later signed release under the same Developer ID designated requirement should retain the grant; the always-on candidate precheck verifies that assumption on every release. Local Network and external-disk access are separate grants. See [the signing rationale and hardware results](../macos-worker-signing.md#one-time-local-network-access).

## Developer Tools grant check

macOS security-assesses (`syspolicyd`, then `XprotectService`) the first run of every new executable. Actions run thousands of fresh binaries, so a Mac whose worker lacks the Developer Tools privacy grant burns large amounts of CPU there (12 to 47 CPU-hours of `XprotectService` per host on 2026-12-10, until `/Users/brianduff/nativelink/nativelink` was added under System Settings › Privacy & Security › Developer Tools and the worker restarted). The grant is manual per Mac ([runbook J5](../../runbooks/ci-worker-runbook.md), [N8](../../runbooks/ci-worker-runbook.md)); this check is what makes a missing one visible.

**When it runs.** On every Mac, after its deploy has passed the normal health probe (and also when the requested release is already installed), so it measures the _new_ binary. A pass records low assessment CPU for the replacement binary; the fleet controls below establish the expected separation. It is deliberately not a preflight check: preflight sees only the old worker, and a grant made while preparing a Mac takes effect only after the worker restarts.

**What it does.** `release-probe --fresh-executables 100` sends the worker an action, pinned to that host and never cached, that copies `/usr/bin/true` 100 times, gives each copy its own ad-hoc signing identifier (a new code-directory hash, as for a freshly linked binary), and runs each. `developer_tools.py` samples `ps -axo pid,time,comm` before and after, measures the host's background `syspolicyd`/`XprotectService` rate over an idle five-second window, retains both windows for daemon continuity checks, and divides the raw batch CPU by 100. Background CPU is never subtracted: queueing or unrelated activity can only raise the result. All three readings must meet the 10 ms budget; any disappearing watched process or decreasing CPU counter makes the measurement unavailable.

**Threshold basis.** The granted/not-granted fleet controls below were measured on 2026-12-10 from cumulative process CPU time (`ps`) at each window's start and end, under build load. CPU columns are seconds of CPU, not elapsed time or percentages.

| Host        | Grant state                                   | Window              | XprotectService CPU | syspolicyd CPU | 1-min load |
| ----------- | --------------------------------------------- | ------------------- | ------------------- | -------------- | ---------- |
| killingtime | granted, worker not yet restarted             | 114 s               | 87 s                | 36 s           | 24         |
| gravitas    | not granted                                   | 114 s (same window) | 76 s                | 41 s           | 14         |
| killingtime | granted + worker restarted                    | 134 s               | 0 s                 | 0.3 s          | 22.9       |
| gravitas    | not granted                                   | 186 s               | 184 s               | 62 s           | 23.9       |
| arbitrary   | granted + restarted                           | 135 s               | 0.07 s              | 0.17 s         | ~5         |
| determinist | granted + restarted (window includes restart) | 135 s               | 0.6 s               | 0.15 s         | ~5         |

Granting without restarting has no effect: killingtime still used 123 CPU seconds in 114 seconds before restart. After restart, combined rates were 0.00224, 0.00178 and 0.00556 CPU seconds per wall second (the last includes restart). In particular, syspolicyd used about 0.2% of a core or less, not a few percent. Gravitas without the grant used 1.026 and 1.323 cores combined, with XprotectService alone using 0.667 and 0.989 cores. The release measures after restarting the worker; after a manual grant, restart it before checking even an unchanged release.

The existing per-executable reading is separate: on a 12-core Mac (Darwin 27.0.1), three runs of 100 written-and-launched executables cost 2.29, 2.37 and 2.63 s of daemon CPU (`syspolicyd` 1.91 to 2.32 s, `XprotectService` 0.31 to 0.38 s), 23 to 26 ms per executable. Its responsible-process grant state was **unconfirmed**; it is an assessing reading, not a confirmed not-granted control. Writing and signing without launching cost 0.08 and 0.20 s (1 to 2 ms each); idle 10-second windows cost 0.05 to 0.17 s of syspolicyd. Signing alone is not a granted control.

**Budget and margins.** Retain 10 ms per executable, or 1 CPU second per 100-executable batch. At the fleet control rates, a 10-second batch would use 0.018–0.056 CPU seconds when granted and restarted (0.18–0.56 ms per executable, at least 18-fold below budget), versus 10.26–13.23 CPU seconds without the grant (103–132 ms, over tenfold above budget). Even XprotectService alone would exceed budget by 6.7–9.9 times in those not-granted windows. The historical assessing batches exceed budget by 2.29–2.63 times. Keeping both daemons preserves that historical assessment signal; granted syspolicyd's maximum observed rate contributes only 0.0224 CPU seconds in ten seconds, about 45 times below the entire budget, so its observed residual cannot cause a false failure at that duration.

These are rate projections, not measured release-probe batch durations: the controls did not count executable launches. The worst granted rate (including restart) takes 180 seconds to accumulate the 1-second budget; the worst steady post-restart rate takes about 447 seconds. A delayed batch or unrelated daemon activity can therefore fail despite a grant, especially near the 330-second action timeout; no finite raw CPU budget proves TCC state. Background CPU is deliberately not subtracted. Confirm the actual batch's near-zero CPU on the next release rather than interpreting the projections as a guarantee for every duration.

**What a failure does.** The host's deploy is kept: the worker is healthy and a missing grant is a performance defect, so it is neither rolled back nor does it stop the other hosts. After the last host, the controller posts an error annotation named `nativelink-developer-tools` on the Buildkite build, listing every affected host with the fix, and fails the step. The host's installer exits 76 and prints `DEVELOPER TOOLS CHECK FAILED on <host>` with the reason. A host that cannot be measured (no `ps` output, `syspolicyd` missing or restarted during the window, the measurement action failed or timed out) fails the same way; nothing is skipped silently. Linux hosts have no such grant and are not checked.

**Checking one Mac without a rollout.** After granting and restarting the worker, run this on **headcrash as nativelink-publisher**. It needs the hub loopback tunnels and the deploy identity and pinned known_hosts prepared as in [Rollback and recovery](#roll-back-or-recover-an-interruption):

```sh
sudo -u nativelink-publisher -H python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py check-developer-tools \
  --host <host> --release /Users/brianduff/nativelink/releases/<build>-<commit> \
  --identity <deploy key> --known-hosts <pinned known_hosts> --team 6ZYE3S7J62
```

**Confirming the grant survives binary replacement.** After approving the next real rollout, check that no `nativelink-developer-tools` annotation appears and that each Mac logs `developer tools check on <host>: attempt N: ... ms of syspolicyd+XprotectService CPU per fresh executable (limit 10.0)` with near-zero daemon CPU for each 100-executable batch, well below 10 ms per executable (the controls project about 0.18–0.56 ms for a ten-second batch). Record the actual batch duration and CPU to confirm this calibration on the first real run. A failure can also mean unrelated daemon load or a delayed batch; it does not establish that the grant was lost. Confirm the responsible process grant state before re-granting; if it was lost, re-grant per runbook J5, and compare `codesign -dv ~/nativelink/nativelink` (identifier `com.brianduff.nativelink`, team `6ZYE3S7J62`) against the previous release to find what changed in the signing identity.

## Release and approve

### Bounded macOS worker logs

The next approved release installs a user LaunchAgent, `com.brianduff.nativelink-log`, on all eight Macs. No root files, cron jobs, or per-host setup are needed. The worker still launches the signed `~/nativelink/nativelink` directly, preserving its macOS privacy identity. Linux worker units have no `StandardOutput`/`StandardError` overrides and continue using journald unchanged.

The rendered worker plist sends stdout and stderr to `~/Library/Logs/nativelink/nativelink.pipe`. The logger reads that FIFO and writes `nativelink.log`, with a **32 MiB active-file cap and eight retained generations** (`nativelink.log.1` newest through `.8` oldest), for at most **288 MiB** of retained log bytes. `hosts.json` declares the policy for each Mac. This reserves nine sizable chunks of recent action diagnostics while reducing the observed multi-gigabyte footprint; the time span depends on workload. Files contain the original bytes, and a record crossing the cap can span two files. Log levels are unchanged.

The worker holds the pipe (`xpcproxy` opens `StandardOutPath`/`StandardErrorPath` with `O_RDWR`), not the rotating regular file. Only the logger opens, closes and renames the regular files, so rotation never restarts or signals the worker and has no copy/truncate race. Because the worker's own descriptors are opened `O_RDWR`, a logger restart does not cause `EPIPE` in the worker; writes buffer in the pipe until the logger resumes draining (if the logger stays down and the pipe buffer fills, worker log writes block). `KeepAlive` restarts an exited logger, whose startup or fatal errors go to the macOS unified log via syslog. If writing or rotating the log file fails (for example `ENOSPC`), the logger stays alive and keeps draining the pipe—dropping those chunks rather than exiting and stalling the worker—and reports the error and dropped byte count to syslog (rate-limited) plus recovery when writes succeed again. As with other process logging, a crash after a pipe read can lose that in-flight chunk (at most 64 KiB); routine rotation does not.

The installer drains/stops the worker, then stops the logger after it drains the pipe. Before publishing the new plists, it creates the FIFO and migrates an oversized legacy log: it folds any pre-existing rotated generations together with the active file, stages the newest 288 MiB in capped generations, replaces the active log last, and prints the exact retained/discarded byte counts. **Older bytes beyond the retention window are discarded on the first rollout**, not archived elsewhere or compressed indefinitely. Staging needs at most another 288 MiB temporarily. The original files remain available if staging fails. Migration does not depend on how compressible the existing 1–2.5 GB logs happen to be.

The logger must report readiness before the worker starts, and unchanged-release deploys and `recover_pending` check its `.ready` lock and start it if unloaded or stopped. The bundle manifest, preflight config diff, install checksums and rollback snapshots cover `log_writer.py`, `log-config.json`, and the logger plist. Rolling back with the new installer restores the previous logger files, or unloads/removes the logger, pipe and lock files when restoring a legacy plist. Retained log history stays available; returning to an older release also returns to its unbounded logging policy. For rollback or recovery across this transition, use a logger-aware release runtime: pre-logger release runtimes reject snapshots containing logger files, and even when restoring a legacy snapshot they leave the `com.brianduff.nativelink-log` LaunchAgent, its files (`~/nativelink/log_writer.py`, `~/nativelink/log-config.json`, `~/Library/LaunchAgents/com.brianduff.nativelink-log.plist`), and the FIFO/lock files in place.

Merging does not change running hosts. The repo owner enables this policy by approving the existing Buildkite rollout block. No fleet installation is part of local validation.

Relevant main-branch changes automatically upload [the release pipeline](../../../../.buildkite/pipeline-nativelink-release.yml). Inputs include the pinned source recipe, patches, worker config, inventory, release code, signing helpers, and pipeline wiring. To build manually, start the mono pipeline on main with `NATIVELINK_RELEASE=1`, for example:

```sh
bk build create -p mono -b main -e NATIVELINK_RELEASE=1
```

Each platform runs the existing patched-source build and its patch regression tests, builds the release health probe with Bazel, and uploads:

```text
nativelink-artifacts/<build-number>-<40-character-commit>/darwin-arm64.tar.gz
nativelink-artifacts/<build-number>-<40-character-commit>/darwin-arm64.tar.gz.sha256
nativelink-artifacts/<build-number>-<40-character-commit>/linux-x86_64.tar.gz
nativelink-artifacts/<build-number>-<40-character-commit>/linux-x86_64.tar.gz.sha256
```

The bundle includes the binary, upstream license, native health probe, host configs, installer, signer/verifier and a SHA-256 manifest for every file. Mac checksums are calculated after signing. Buildkite artifacts are the versioned publication; retain the build/artifacts for as long as that version might need redeployment. There is no mutable `latest` download.

Inspect both build jobs and their artifacts, then unblock **Roll out NativeLink <version>?**. The deploy job selects only those artifacts from the two named build steps in that same build. Approving another build selects another version. Retry the deploy job of an existing approved build to redeploy that exact version while its artifacts remain available.

The controller checks the complete scheduler inventory and stages/checks every host before draining any. It rejects missing/extra/duplicate workers, paused/draining workers, capacity/path drift, checksum failures, unexpected archive files and bad signatures. Every Mac also runs the candidate signed binary under a separate temporary user LaunchAgent to retry a bounded TCP connection to the hub client port. Any failed check fails the whole fleet preflight before a pending transaction or drain; the controller names all failed hosts and prints exact SSH helper commands. This check runs on every rollout, with no skip flag. Preflight prints the full installed-versus-rendered diff of every managed config and service file on every host before any drain begins, without blocking intentional config updates. On Macs it then fails if the rendered launchd plist is missing any `NL_*` environment variable that `worker-macos.json5` expands. Existing release directories are reused only when their complete verified manifests match.

For each host it records a pending transaction, drains existing actions (up to 45 minutes), saves and hashes the previous executable/config/service, stops the worker, installs and verifies the candidate, and starts the worker. macOS receives the rendered plist; Linux receives the rendered JSON5 and `90-release.conf`. Per-host settings (`hub_host`, Linux `remote_cache_compression`, slots, content cap, and store path) come explicitly from `hosts.json`, with no environment overrides or machine sizing heuristics.

The worker must register under a new scheduler ID with the declared slots. The native REAPI probe then stages an input, executes through that worker's action wrapper, and uploads an output whose SHA-256 must match. The response must identify that exact new worker ID. This operational action is explicitly non-cacheable; no Bazel cache is cleared or disabled. The first failure restores the saved installation, health-checks it (preferring the previous good release's probe when available), clears the pending fence once restore succeeds, returns a failed job, and stops the rollout. If recovery itself fails or the deploy is interrupted before restore completes, the pending record remains and every subsequent rollout refuses to proceed. Post-deploy cleanup runs after the new release is verified and saved; cleanup errors log a loud warning without failing the healthy deploy or rolling the host back.

## Roll back or recover an interruption

Run the controller on headcrash **as the `nativelink-publisher` account** (`sudo -u nativelink-publisher -H ...`) from a trusted checkout so it shares `~nativelink-publisher/nativelink-release/fleet.lock` and `pending.json` with Buildkite deployments. Running as another user (such as `bduff` or `root`) or with an overridden `HOME` is rejected before touching state.

Materialize the deployment SSH private key and pinned `known_hosts` file (from the host's credential store or the `NATIVELINK_DEPLOY_SSH_KEY` / `NATIVELINK_DEPLOY_KNOWN_HOSTS` Buildkite secrets) in a `0700` directory owned by `nativelink-publisher` with `0600` files, and remove that directory when finished. The expected Apple team ID is required even when recovering a Linux host; one command works for the whole fleet.

To recover the host recorded in `~nativelink-publisher/nativelink-release/pending.json`:

```sh
sudo -u nativelink-publisher -H python3 -B \
  /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback \
  --identity /tmp/nl-creds/nativelink-key \
  --known-hosts /tmp/nl-creds/nativelink-known-hosts --team APPLETEAM1
```

If the failed candidate's installer or probe itself is defective, pass `--release` naming a known-good installed release directory on that host; the controller runs `recover_pending` from that release's runtime while still clearing the pending candidate. Across the macOS bounded-logging transition, name a logger-aware installed release directory (for example, the current logger-enabled release, not a pre-logger release): a pre-logger runtime rejects snapshots that contain logger files, and even when restoring a legacy snapshot it leaves the `com.brianduff.nativelink-log` LaunchAgent, `~/nativelink/log_writer.py`, `~/nativelink/log-config.json`, `~/Library/LaunchAgents/com.brianduff.nativelink-log.plist`, and `~/Library/Logs/nativelink/nativelink.pipe` (plus `.lock`/`.ready`) in place:

```sh
sudo -u nativelink-publisher -H python3 -B \
  /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback \
  --release /Users/brianduff/nativelink/releases/<known-good-version> \
  --identity /tmp/nl-creds/nativelink-key \
  --known-hosts /tmp/nl-creds/nativelink-known-hosts --team APPLETEAM1
```

For an intentional rollback after a successful rollout, name the host and its current installed release directory (from the deploy log; across the macOS bounded-logging transition, pass the currently deployed logger-aware release directory rather than the earlier pre-logger release so the logger agent, its files, and the FIFO are unloaded and removed):

```sh
sudo -u nativelink-publisher -H python3 -B \
  /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback \
  --host rascal --release /Users/brianduff/nativelink/releases/123-0123456789012345678901234567890123456789 \
  --identity /tmp/nl-creds/nativelink-key \
  --known-hosts /tmp/nl-creds/nativelink-known-hosts --team APPLETEAM1
```

To recover an interrupted hub rollout (`~nativelink-publisher/nativelink-release/hub-pending.json`) or explicitly roll the hub back to its saved `previous` snapshot (on a cold cache if CAS directories were retired):

```sh
sudo -u nativelink-publisher -H python3 -B \
  /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback-hub \
  --identity /tmp/nl-creds/nativelink-key \
  --known-hosts /tmp/nl-creds/nativelink-known-hosts
```

Pass `--release /home/bduff/nativelink-macos-hub/releases/<version>` for an intentional hub rollback after a successful rollout, or to run recovery from a specific known-good hub release directory.

Recovery (automatic or via `pending.json`) restores the pre-deploy installation and keeps `previous` and `previous_release` pointing at the release before that, while recording the consumed recovery snapshot and failed candidate release as owned so cleanup removes them on the next successful deploy. An explicit rollback goes one release back (to `previous`) and verifies the stored snapshot's checksums and Mac signature again, draining/restarting only that worker and performing the same registration/action check. After a Mac's first signed deploy over an unsigned baseline, the retired bootstrap snapshot is removed and neither `previous` nor `previous_release` exists, so explicit rollback fails with `No previous installation recorded`; explicit rollback becomes available on that Mac only after a second signed release is deployed (if recovery runs for a committed first bootstrap deploy whose `pending.json` fence was not yet cleared, `recover_pending` verifies the signed installation and clears the fence without rolling back). Repeating an explicit rollback restores the same saved `previous` version; it does not toggle back to a failed candidate. Recover a pending host before rolling back another. Do not remove the pending record to force progress. A normal termination asks the installer to restore the previous version; after a machine crash or SIGKILL the durable record is the recovery path.

## Retention and cleanup

`~/nativelink/release-state.json` records ownership. Successful deployment keeps the current release and, once a signed baseline exists, the previous release and previous executable/config/service snapshot; after a Mac's first signed deploy over an unsigned baseline, cleanup retires and removes that unsigned bootstrap snapshot (`previous` and `previous_release` stay `null`), so explicit rollback becomes available on that Mac only after a second signed release is deployed. Cleanup persists state as each retired snapshot, superseded binary, or release is removed and tolerates already-removed entries so a partial failure cannot wedge later cleanups. It removes older recorded releases/snapshots and the superseded versioned executable only after verifying it still has the recorded digest. Stores recorded from installations replaced by this deploy are eligible only after neither current nor previous references them and only under explicit NativeLink roots. A symlink or unexpected path fails cleanup with a loud warning without rolling back the healthy deploy.

Unknown legacy binaries and old stores are not inferred from names such as `1.6.6`, scanned or deleted. Without a recorded installation relationship the deploy cannot prove it replaced them. Inspect those once under the existing host maintenance runbook. Cleanup never touches Bazel caches, output bases, simulator data, the hub's stores or other applications' directories.

## Add or change a host

Add one explicit object to `hosts.json` with its login user, absolute home/store path, native platform, current slots and current content cap. Verify those values against its installed configuration and scheduler listing; do not copy another machine's resource limits. Linux hosts also need the existing sandbox and user service; Macs need the stable `~/nativelink/nativelink` path (and one-time privacy grants for hosts with external-disk stores). Add its verified SSH host key and deployment authorization, then update the Prometheus inventory as usual.

Run `bazel build //tools/remote-execution:release_files //tools/remote-execution/nativelink/release-probe:release-probe` and `bazel test //tools/remote-execution:release_test //tools/remote-execution/nativelink/release-probe:release-probe_test`. Review the rendered config in the versioned artifact. A new architecture or Linux libc baseline needs its own builder/artifact, never a guessed compatible binary. The inventory is also a capacity safeguard: an intentional slot or store-cap change in `hosts.json` is a planned config update applied by the gated rollout (preflight prints the diff and proceeds when the installed worker still matches the last deployed declaration; when `release-state.json` has no recorded `release` yet, preflight accepts a slot change only if `hosts.json` declares `previous_slots` matching the live slot count with the same `store_cap` and `data` path). Once a release is recorded, preflight compares against that recorded release rather than `previous_slots`. Pre-deploy scheduler checks (`fleet_ready`, preflight registration, drain) accept that verified installed slot count; the newly declared count is required only after installation. A registered count that matches neither the installed nor the declared value still fails as slot drift. A mismatched store path, or a host whose live config was edited away from that prior declaration, still fails closed. A routine binary rollout does not relocate a worker. Install the worker `memory.conf` drop-in and daemon-reload it before approving a slot-count rollout so the cgroup cap is in effect when the new slots start.
