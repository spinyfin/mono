# Remote screenshot service (capture-service) operations

Fleet capture runs as GUI LaunchAgents on every darwin-arm64 host in
[`tools/remote-execution/nativelink/release/hosts.json`](../../../remote-execution/nativelink/release/hosts.json).
It reuses NativeLink's pinned SSH channel, signing scripts, and one-at-a-time
rollout fence. It has its own install root (`~/capture-service`), LaunchAgent
labels, mTLS material, and pending-transaction file. A capture rollout never
drains or restarts NativeLink.

**This change ships inert.** Nothing is installed until the repo owner starts a
main Buildkite build with `CAPTURE_RELEASE=1` and approves the block step, and
until Screen Recording is granted to `com.brianduff.capture-helper` on each
host. The installer never prompts for consent.

## One-time owner setup

1. Store capture-specific TLS material as Buildkite cluster secrets (owner-only
   files, never in the checkout or a release archive):
   - `CAPTURE_TLS_CA_CERT` / `CAPTURE_TLS_CA_KEY` — the capture CA. The key
     stays on the hub.
   - `CAPTURE_TLS_ENGINE_CERT` / `CAPTURE_TLS_ENGINE_KEY` — engine client leaf
     with URI SAN `urn:capture:client:engine`. This key never lands on a
     capture host.
     Each host leaf is issued at deploy time from the CA, with DNS SAN
     `<host>.local`.
2. Reuse the existing NativeLink deploy secrets
   (`NATIVELINK_DEPLOY_SSH_KEY`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`) and
   `BOSS_DEVELOPER_TEAM_ID`.
3. Provision the dedicated Cube pool and home on each darwin-arm64 host (never
   reusing or touching the worker pool under `~/.local/share/cube`):
   - `~/capture-service/cube` — dedicated Cube pool directory (`CUBE_DATA_DIR`).
     Register every repository listed in `allowed_repositories` in
     `tools/capture-service/deploy/config.json` inside this pool.
   - `~/capture-service/home` — dedicated service home directory.
   - Executables are installed under `~/capture-service/bin/` so they never
     collide with `~/capture-service/cube`.
4. Run a `CAPTURE_RELEASE=1` main build to stage the signed release (including
   `capture-helper`) on each host. The initial preflight will report missing
   Screen Recording grants and exit 77 until the owner grants them.
5. On each darwin-arm64 host in `hosts.json`, grant Screen Recording to the
   staged signed helper identity `com.brianduff.capture-helper`
   (System Settings → Privacy & Security → Screen Recording). Confirm an Aqua
   GUI session is logged in on the console. Do not use `tccutil` or
   AppleScript; those are not a grant.
6. Approve the Buildkite block step (or re-run the rollout after granting) on
   a `CAPTURE_RELEASE=1` main build.

## Starting a release

```sh
bk build create -p mono -b main -e CAPTURE_RELEASE=1
```

The selector uploads `.buildkite/pipeline-capture-release.yml`. Ordinary
verification and `boss-release-decide` do not run on that build.

1. `capture-release-prepare` cuts `capture-v0.1.N` through `tools/release`.
2. `capture-release-build-darwin` builds `capture-service`, `capture-runner`,
   `capture-helper`, and the bundled `cube` on `macos-arm64`, signs the three
   capture identities with `sign-boss-app.sh sign-tool`, packs a checksummed
   `darwin-arm64` tar.gz, and uploads it as a GitHub Release asset and a
   Buildkite artifact. Bazel is pinned from `.bazelversion`; host `jj` is
   verified, not installed from PATH guesses at deploy time.
3. `capture-release-publish` publishes the GitHub release.
4. `capture-release-approve` waits for the repo owner.
5. `capture-release-deploy` runs on `headcrash` (`nativelink-grafana` queue)
   with `concurrency_group: mono-nativelink-workers`, so it never overlaps a
   NativeLink worker deploy.

## Rollout

Canary is `anaplian`, then the remaining darwin-arm64 hosts one at a time:

stage and verify → preflight (GUI session, helper Screen Recording checked in
`gui/<uid>`, dedicated Cube pool and registered repositories, pinned
bazel/jj) → write drain fence (`~/capture-service/draining`) and wait for
`admission.lock` and all `~/capture-service/jobs/*/ownership.json` journals to
reach `complete` (including cleanup; never touching NativeLink) → stop both
LaunchAgents → atomically install into `~/capture-service/bin/` → install TLS
material → start `com.brianduff.capture-watchdog` then
`com.brianduff.capture-service` and verify active → host canary smoke capture
(PNG + verified journal cleanup) → hub `capture-service diagnose` with the
engine client cert.

The hub transaction (`~/capture-release/pending.json`) stays open through
`deploy`, `smoke`, and `diagnose`. On any failure after start, the controller
runs `recover_pending` to stop the new agents, restore the previous verified
snapshot, verify both agents are active, clear the drain fence, and stop the
rollout. If restoring fails, the drain fence and `~/capture-release/pending.json`
remain in place so the host stays unavailable and fenced. First installs are
marked explicitly and removed on failure instead of reporting a restore.
Recover an interrupted host before staging another release:

```sh
python3 -B tools/capture-service/deploy/controller.py rollback \
  --identity <deploy-key> --known-hosts <known_hosts> --team <team-id> \
  --host <name> --release <installed-release-dir>
```

The engine reads `inventory.json` (version 1 with per-host `repositories`),
`ca.crt`, `client.crt`, and `client.key` from its capture state directory. The
controller writes these files via `--engine-dir` or the `install-engine`
command and never copies `ca-key.pem` into the engine directory.

## Permission preflight

`python3 runtime/install.py preflight <release> <host> <team>` checks
`capture-helper preflight` inside the `gui/<uid>` launchd domain (via
`launchctl asuser`), verifies the Aqua session, display, lock state (parsed
with `plistlib`), and dedicated Cube pool/repositories, reports each missing
item by host, and exits 77. Missing Screen Recording, a locked screen, a
missing display, or a non-Aqua console session is an installation
prerequisite, not a silently skipped Mac. Grant on the host, then rerun the
rollout.

## Certificate rotation

Issue a new leaf from the CA (90-day default). `deploy` applies new TLS
material even when the binary version is unchanged, and `rotate-tls` rotates
TLS in place: both install the new leaf/key and CA bundle (combining old and
new CAs when `--previous-ca` is supplied), reload the running service with
`SIGHUP`, and verify the served leaf certificate fingerprint. On verification
failure the previous TLS material is restored and reloaded.

For a CA rotation, supply `--previous-ca <old-ca.pem>` so both the hosts'
`client-ca.pem` and the engine's `ca.crt` trust both old and new CAs during
the overlap window. Rotate the engine client identity the same way: install the
new `client.crt` and `client.key` via `install-engine`, reload the engine, then
remove the old identity from `allowed_identities`. The CA key never leaves the
hub.

## Labels and paths

| Item                 | Value                                                          |
| -------------------- | -------------------------------------------------------------- |
| Service LaunchAgent  | `com.brianduff.capture-service`                                |
| Watchdog LaunchAgent | `com.brianduff.capture-watchdog` (`capture-runner watch-host`) |
| Helper identity      | `com.brianduff.capture-helper`                                 |
| Install root         | `~/capture-service`                                            |
| Installed binaries   | `~/capture-service/bin/`                                       |
| Dedicated Cube pool  | `~/capture-service/cube` (`CUBE_DATA_DIR`)                     |
| Dedicated home       | `~/capture-service/home`                                       |
| Drain fence          | `~/capture-service/draining`                                   |
| Listen               | `0.0.0.0:7443`                                                 |
| Hub fence            | `~/capture-release/pending.json`                               |
| Engine files         | `inventory.json`, `ca.crt`, `client.crt`, `client.key`         |
| Logs                 | `~/Library/Logs/capture-service/`                              |
