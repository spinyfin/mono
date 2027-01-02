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

1. Grant Screen Recording to the signed helper identity
   `com.brianduff.capture-helper` on every darwin-arm64 host in `hosts.json`
   (System Settings → Privacy & Security → Screen Recording). Confirm an Aqua
   GUI session is logged in on the console. Do not use `tccutil` or
   AppleScript; those are not a grant.
2. Store capture-specific TLS material as Buildkite cluster secrets (owner-only
   files, never in the checkout or a release archive):
   - `CAPTURE_TLS_CA_CERT` / `CAPTURE_TLS_CA_KEY` — the capture CA. The key
     stays on the hub.
   - `CAPTURE_TLS_ENGINE_CERT` / `CAPTURE_TLS_ENGINE_KEY` — engine client leaf
     with URI SAN `urn:capture:client:engine`. This key never lands on a
     capture host.
     Each host leaf is issued at deploy time from the CA, with DNS SAN
     `<host>.local`.
3. Reuse the existing NativeLink deploy secrets
   (`NATIVELINK_DEPLOY_SSH_KEY`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`) and
   `BOSS_DEVELOPER_TEAM_ID`.
4. Approve the Buildkite block step on a `CAPTURE_RELEASE=1` main build.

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

stage and verify → preflight (GUI session, helper Screen Recording, pinned
bazel/jj) → drain capture jobs (not NativeLink) → stop both LaunchAgents →
atomically install → write overlapping TLS leaves → start
`com.brianduff.capture-watchdog` then `com.brianduff.capture-service` → host
helper smoke → hub `capture-service diagnose` with the engine client cert.

On failure the previous verified snapshot is restored and the rollout stops.
An interrupted host is recorded in `~/capture-release/pending.json` on the hub.
Recover it before staging another release:

```sh
python3 -B tools/capture-service/deploy/controller.py rollback \
  --identity <deploy-key> --known-hosts <known_hosts> --team <team-id> \
  --host <name> --release <installed-release-dir>
```

The engine reads `~/capture-release/endpoints.json` and
`~/capture-release/trust/ca.pem`, generated from the same inventory.

## Permission preflight

`python3 runtime/install.py preflight <release> <host> <team>` reports each
missing grant by host and exits 77. Missing Screen Recording, a locked screen,
or a non-Aqua console session is an installation prerequisite, not a silently
skipped Mac. Grant on the host, then rerun the rollout.

## Certificate rotation

Issue a new leaf from the CA (90-day default). Deploy drains capture jobs,
keeps `previous-server.pem` for overlap, then restarts both LaunchAgents.
The running service also reloads trust on SIGHUP if an operator rotates
leaves without a binary change. Rotate the engine client the same way:
install the new client cert on the hub, reload the engine, then remove the
old identity from `allowed_identities`. The CA key never leaves the hub.

## Labels and paths

| Item                 | Value                                                          |
| -------------------- | -------------------------------------------------------------- |
| Service LaunchAgent  | `com.brianduff.capture-service`                                |
| Watchdog LaunchAgent | `com.brianduff.capture-watchdog` (`capture-runner watch-host`) |
| Helper identity      | `com.brianduff.capture-helper`                                 |
| Install root         | `~/capture-service`                                            |
| Listen               | `0.0.0.0:7443`                                                 |
| Hub fence            | `~/capture-release/pending.json`                               |
| Logs                 | `~/Library/Logs/capture-service/`                              |
