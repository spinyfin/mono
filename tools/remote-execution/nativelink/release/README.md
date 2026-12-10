# NativeLink worker releases

The mono Buildkite pipeline builds the pinned, patched worker with [`build-worker.sh`](../build-worker.sh) on macOS arm64 and Linux x86_64. Mac signing and install-time verification reuse the Developer ID tooling introduced in [mono#4383](https://github.com/spinyfin/mono/pull/4383). The hub process has a different patch set and is not restarted by a worker rollout, including when updating headcrash's worker.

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
5. Keep the stable `~/nativelink/nativelink` executable path on each Mac. If a Mac is still running an unsigned or ad-hoc signed worker at that path, the first rollout deploys the signed release and records that existing installation (binary, config, and checksums) as a one-time bootstrap rollback target; once a signed release is healthy, the bootstrap target is retired and normal signed-to-signed rollback rules apply. For hosts whose store is on an external disk, complete the one-time [macOS disk-access grant](../macos-worker-signing.md#one-time-grant-and-action-responsibility) on that Mac. Complete the [one-time Local Network grant](#one-time-local-network-grant) on every Mac too. Complete the [Developer Tools grant](#developer-tools-grant-and-its-per-release-check) on every Mac as well; it is a performance grant, so a missing one fails the rollout's last step loudly but never blocks or undoes a deploy. Deployment does not grant macOS privacy permissions or move zakalwe's store.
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

## Developer Tools grant and its per-release check

macOS runs a security assessment (`syspolicyd` plus `XprotectService`) the first time any new executable runs. NativeLink actions run thousands of freshly built binaries, so a Mac whose worker lacks System Settings → Privacy & Security → Developer Tools → `/Users/brianduff/nativelink/nativelink` spends hours of CPU on it (12–47 CPU-hours of `XprotectService` per host before the grant, measured 2026-12-10). It is a TCC grant, so it cannot be set from a command line without MDM and applies only to a worker started after it exists. The exact steps are runbook step J5 and N8 (`tools/remote-execution/runbooks/ci-worker-runbook.md`).

**Every Mac deploy checks it.** After a Mac's deploy is committed and healthy, `install.py` asks the new worker to write, ad-hoc sign and execute 200 executables that have never run on that Mac (`release-probe --fresh-executables 200`; every run uses fresh code-signing identifiers, so an assessment cache from an earlier run cannot make a later one look granted). It reads `ps` CPU time for `syspolicyd` and `XprotectService` before and after, and compares the delta per executable with a limit of **15 ms**:

| Measurement (a Mac without the grant for the measuring shell, 2026-12-10) | CPU of both daemons                                                                |
| ------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| 100 fresh executables                                                     | 3.3–7.0 s (`syspolicyd` 2.7–2.9 s; `XprotectService` 0.4–4.3 s, content dependent) |
| 200 fresh executables                                                     | 4.9 s, 25 ms each (the lowest rate seen)                                           |
| 100 runs of one executable                                                | 0.04 s, so the cost is per fresh executable                                        |
| 20 s idle on a Mac busy with builds (noise floor)                         | 0.9 s, under 9 ms per executable of window                                         |

The limit sits between the lowest assessed rate (25 ms) and the noise floor (under 9 ms). Hosts that hold the grant could not be touched to measure the granted side; it is inferred from the idle control and from the earlier observation that the grant drops `XprotectService` to about 0 s and `syspolicyd` to a few percent. CPU time only rises, so noise can make a granted host look missing but never the reverse; the check therefore takes up to three attempts and a single granted attempt settles it.

The outcome is one of three, and none passes silently:

- **granted**: the host's log says `Developer Tools grant confirmed on <host>` with the measured CPU.
- **missing**: `install.py` exits 76 after printing `<host> is MISSING the Developer Tools grant`, the measurement and the fix.
- **unavailable**: the measurement could not be taken (no registered worker, the probe action failed, `ps` unreadable or a daemon exited mid-measurement). This exits 76 too, reading `Could NOT verify the Developer Tools grant on <host>`. A check that cannot measure fails; it never passes.

Exit 76 means the deploy itself succeeded, so the controller does not roll back, keeps no pending fence, and carries on to the remaining hosts (a missing grant costs CPU, not capacity, and holding the fleet back would delay releases for a Mac that works). After the last host it prints and annotates the build (`buildkite-agent annotate --style error`, context `nativelink-developer-tools`) with every failing host and its fix, then fails the deploy step, so the build is red until it is fixed. It is deliberately not a preflight check: preflight tests the running worker before the new binary exists, and the grant is only provable after the worker restarts on the new binary. Linux hosts report `not applicable`.

To re-run the check on one Mac outside a release (for example after granting it), from headcrash:

```sh
python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py check-developer-tools \
  --host anaplian --release /Users/brianduff/nativelink/releases/<build-number>-<40-character-commit> \
  --identity /absolute/nativelink-key --known-hosts /absolute/nativelink-known-hosts \
  --team 6ZYE3S7J62
```

It runs one non-cacheable action on that Mac's live worker and changes nothing else.

**Does the grant survive a binary replacement?** The binary is Developer ID signed with a fixed identifier (`com.brianduff.nativelink`, team `6ZYE3S7J62`), so it should, but that is not yet verified. The first release after this check lands verifies it on all eight Macs: each Mac's deploy replaces `~/nativelink/nativelink` and restarts the worker, then runs this check. If the deploy job ends green and every Mac's log says `Developer Tools grant confirmed`, the grant survived. If it ends red naming Macs as missing the grant, it did not, and the grant must be redone after every release; report that.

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

Recovery (automatic or via `pending.json`) restores the pre-deploy installation and keeps `previous` and `previous_release` pointing at the release before that, while recording the consumed recovery snapshot and failed candidate release as owned so cleanup removes them on the next successful deploy. An explicit rollback goes one release back (to `previous`) and verifies the stored snapshot's checksums and Mac signature again, draining/restarting only that worker and performing the same registration/action check. After a Mac's first signed deploy over an unsigned baseline, the retired bootstrap snapshot is removed and neither `previous` nor `previous_release` exists, so explicit rollback fails with `No previous installation recorded`; explicit rollback becomes available on that Mac only after a second signed release is deployed (if recovery runs for a committed first bootstrap deploy whose `pending.json` fence was not yet cleared, `recover_pending` verifies the signed installation and clears the fence without rolling back). Repeating an explicit rollback restores the same saved `previous` version; it does not toggle back to a failed candidate. Recover a pending host before rolling back another. Do not remove the pending record to force progress. A normal termination asks the installer to restore the previous version; after a machine crash or SIGKILL the durable record is the recovery path.

## Retention and cleanup

`~/nativelink/release-state.json` records ownership. Successful deployment keeps the current release and, once a signed baseline exists, the previous release and previous executable/config/service snapshot; after a Mac's first signed deploy over an unsigned baseline, cleanup retires and removes that unsigned bootstrap snapshot (`previous` and `previous_release` stay `null`), so explicit rollback becomes available on that Mac only after a second signed release is deployed. Cleanup persists state as each retired snapshot, superseded binary, or release is removed and tolerates already-removed entries so a partial failure cannot wedge later cleanups. It removes older recorded releases/snapshots and the superseded versioned executable only after verifying it still has the recorded digest. Stores recorded from installations replaced by this deploy are eligible only after neither current nor previous references them and only under explicit NativeLink roots. A symlink or unexpected path fails cleanup with a loud warning without rolling back the healthy deploy.

Unknown legacy binaries and old stores are not inferred from names such as `1.6.6`, scanned or deleted. Without a recorded installation relationship the deploy cannot prove it replaced them. Inspect those once under the existing host maintenance runbook. Cleanup never touches Bazel caches, output bases, simulator data, the hub's stores or other applications' directories.

## Add or change a host

Add one explicit object to `hosts.json` with its login user, absolute home/store path, native platform, current slots and current content cap. Verify those values against its installed configuration and scheduler listing; do not copy another machine's resource limits. Linux hosts also need the existing sandbox and user service; Macs need the stable `~/nativelink/nativelink` path (and one-time privacy grants for hosts with external-disk stores). Add its verified SSH host key and deployment authorization, then update the Prometheus inventory as usual.

Run `bazel build //tools/remote-execution:release_files //tools/remote-execution/nativelink/release-probe:release-probe` and `bazel test //tools/remote-execution:release_test //tools/remote-execution/nativelink/release-probe:release-probe_test`. Review the rendered config in the versioned artifact. A new architecture or Linux libc baseline needs its own builder/artifact, never a guessed compatible binary. The inventory is also a capacity safeguard: an intentional slot or store-cap change in `hosts.json` is a planned config update applied by the gated rollout (preflight prints the diff and proceeds when the installed worker still matches the last deployed declaration; when `release-state.json` has no recorded `release` yet, preflight accepts a slot change only if `hosts.json` declares `previous_slots` matching the live slot count with the same `store_cap` and `data` path). Once a release is recorded, preflight compares against that recorded release rather than `previous_slots`. Pre-deploy scheduler checks (`fleet_ready`, preflight registration, drain) accept that verified installed slot count; the newly declared count is required only after installation. A registered count that matches neither the installed nor the declared value still fails as slot drift. A mismatched store path, or a host whose live config was edited away from that prior declaration, still fails closed. A routine binary rollout does not relocate a worker. Install the worker `memory.conf` drop-in and daemon-reload it before approving a slot-count rollout so the cgroup cap is in effect when the new slots start.
