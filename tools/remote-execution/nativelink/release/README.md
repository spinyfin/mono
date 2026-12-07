# NativeLink worker releases

The mono Buildkite pipeline builds the pinned, patched worker with [`build-worker.sh`](../build-worker.sh) on macOS arm64 and Linux x86_64. Mac signing and install-time verification reuse the Developer ID tooling introduced in [mono#4383](https://github.com/spinyfin/mono/pull/4383). The hub process has a different patch set and is not restarted by a worker rollout, including when updating headcrash's worker.

## Enable deployment

**Merging enables release selection and builds; live deployment stays behind the Buildkite block. The repo owner must provision deployment credentials and verify the initial signed installations before approving the first rollout.**

The controller uses the existing `nativelink-grafana` queue on headcrash. A single SSH controller keeps one fleet-wide lock and durable recovery state. Host-pinned Buildkite jobs would run under the wrong account on Linux (`buildkite-agent`, while workers belong to `bduff`), and separate jobs would need an additional fleet coordinator to handle cancellation and partial rollouts. SSH runs the existing unprivileged launchd/systemd user services directly.

Required setup:

1. Give the headcrash Buildkite agent Python 3.9 or newer, OpenSSH, and a writable `~/nativelink-release` directory. Keep that directory across checkouts and agent restarts. The Linux builder must use x86_64 Ubuntu 26.04, matching the inventoried workers' libc; the Mac builder uses the existing `macos-arm64` queue and matching Xcode. Builders need the same Git/Bazel prerequisites as `build-worker.sh`.
2. Keep the existing signing secrets available to the Mac build step: `BOSS_DEVELOPER_ID_P12_BASE64`, `BOSS_DEVELOPER_ID_P12_PASSWORD`, `BOSS_DEVELOPER_ID_APPLICATION`, and `BOSS_DEVELOPER_TEAM_ID`. See [Boss signing](../../../boss/docs/boss-app-signing.md). No certificate or private key belongs in this directory.
3. Add Buildkite secrets `NATIVELINK_DEPLOY_SSH_KEY` (an OpenSSH private key) and `NATIVELINK_DEPLOY_KNOWN_HOSTS` (the independently verified host-key entries for every name in `hosts.json`). Authorize that key for `brianduff` on the Macs and `bduff` on Linux, including headcrash itself. Limit access to the trusted main deployment step. The controller uses strict host-key verification; it never learns host keys during deployment. Do not use an unverified `ssh-keyscan` result as the trust root.
4. Permit remote SSH forwarding of loopback ports 19781 and 19782 on each worker. Each serial SSH command forwards those ports to headcrash's loopback NativeLink admin port 50071 and client port 50051 respectively. The admin API is not exposed on the network, and the health client needs only loopback access on each Mac rather than a new local-network privacy grant. A port conflict fails before the installer starts. No root or sudo is used.
5. On each Mac, complete the [signed-worker baseline and privacy grants](../macos-worker-signing.md). The baseline binary must already pass the existing verifier, because rollback to an unverified binary is refused. Keep the stable `~/nativelink/nativelink` executable path. Deployment does not grant macOS privacy permissions or move zakalwe's store.
6. Confirm every listed host is online and matches its declared settings. Ensure existing Linux user units, resource-limit drop-ins, sandbox script and sync timer are installed. The rollout changes only the worker executable/config and a final ExecStart drop-in; it preserves resource-limit drop-ins and the separately maintained sandbox.

The observed fleet on 2026-12-06 was eight Macs (`anaplian`, `skaffen`, `arbitrary`, `determinist`, `rascal`, `zakalwe`, `gravitas`, `killingtime`) and three connected Linux workers (`empiricist`, `zoologist`, `headcrash`). Their committed settings were read from live plists/configs and compared with scheduler registration. `diziet` remains in the inventory using its documented two slots, 150 GB cap and `~/nativelink/worker-v1.8` path; SSH timed out and it was absent from the scheduler. It must reconnect and pass the same preflight before deployment can begin. The previously documented Linux counts of 12 on empiricist and 2 on zoologist are stale: the live values are 20 and 3. This release preserves those values.

## Release and approve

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

The controller checks the complete scheduler inventory and stages/checks every host before draining any. It rejects missing/extra/duplicate workers, paused/draining workers, capacity/path drift, checksum failures, unexpected archive files and bad signatures. Existing release directories are reused only when their complete verified manifests match.

For each host it records a pending transaction, drains existing actions (up to 45 minutes), saves and hashes the previous executable/config/service, stops the worker, installs and verifies the candidate, and starts the worker. macOS receives the rendered plist; Linux receives the rendered JSON5 and `90-release.conf`. The three capacity/path settings come directly from `hosts.json`, with no environment overrides or machine sizing heuristics.

The worker must register under a new scheduler ID with the declared slots. The native REAPI probe then stages an input, executes through that worker's action wrapper, and uploads an output whose SHA-256 must match. The response must identify that exact new worker ID. This operational action is explicitly non-cacheable; no Bazel cache is cleared or disabled. The first failure restores the saved installation and health-checks it, returns a failed job, and stops the rollout. If recovery itself fails, the pending record remains and every subsequent rollout refuses to proceed.

## Roll back or recover an interruption

Run the controller on headcrash from a trusted checkout. Use the deployment key and pinned host-key file from the host's credential store, or materialize the same Buildkite secrets in a private temporary directory. The expected Apple team ID is required even when recovering a Linux host; one command works for the whole fleet.

To recover the host recorded in `~/nativelink-release/pending.json`:

```sh
python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback \
  --identity /private/credentials/nativelink-key \
  --known-hosts /private/credentials/nativelink-known-hosts --team APPLETEAM1
```

For an intentional rollback after a successful rollout, name the host and its installed release directory (from the deploy log):

```sh
python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback \
  --host rascal --release /Users/brianduff/nativelink/releases/123-0123456789012345678901234567890123456789 \
  --identity /private/credentials/nativelink-key \
  --known-hosts /private/credentials/nativelink-known-hosts --team APPLETEAM1
```

Rollback verifies the stored snapshot's checksums and Mac signature again, drains/restarts only that worker and performs the same registration/action check. Repeating rollback restores the same saved version; it does not toggle to a failed candidate. Recover a pending host before rolling back another. Do not remove the pending record to force progress. A normal termination asks the installer to restore the previous version; after a machine crash or SIGKILL the durable record is the recovery path.

## Retention and cleanup

`~/nativelink/release-state.json` records ownership. Successful deployment keeps the current release, previous release and previous executable/config/service snapshot. It removes older recorded releases/snapshots and the superseded versioned executable only after verifying it still has the recorded digest. Stores recorded from installations replaced by this deploy are eligible only after neither current nor previous references them and only under explicit NativeLink roots. A symlink or unexpected path fails cleanup.

Unknown legacy binaries and old stores are not inferred from names such as `1.6.6`, scanned or deleted. Without a recorded installation relationship the deploy cannot prove it replaced them. Inspect those once under the existing host maintenance runbook. Cleanup never touches Bazel caches, output bases, simulator data, the hub's stores or other applications' directories.

## Add or change a host

Add one explicit object to `hosts.json` with its login user, absolute home/store path, native platform, current slots and current content cap. Verify those values against its installed configuration and scheduler listing; do not copy another machine's resource limits. Linux hosts also need the existing sandbox and user service; Macs need the signed baseline and privacy grants. Add its verified SSH host key and deployment authorization, then update the Prometheus inventory as usual.

Run `bazel build //tools/remote-execution:release_files //tools/remote-execution/nativelink/release-probe:release-probe` and `bazel test //tools/remote-execution:release_test //tools/remote-execution/nativelink/release-probe:release-probe_test`. Review the rendered config in the versioned artifact. A new architecture or Linux libc baseline needs its own builder/artifact, never a guessed compatible binary. The inventory is also a capacity safeguard: an intentional slot/cap/store migration must first reconcile the installed baseline with the reviewed inventory; a routine binary rollout cannot silently resize or relocate a worker.
