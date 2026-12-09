# Signed Mac workers and removable storage

This ships inert until the owner builds and reinstalls the signed worker on each Mac and grants access once. It changes neither worker slots nor store caps. Keep the executable at `~/nativelink/nativelink`; every Mac worker needs a one-time disk/volume grant on that signed executable even when `NL_WORKER_DATA` stays on the internal disk, because remote actions and tests execute under `com.brianduff.nativelink` responsibility and any host with an external `/Volumes/*` mount blocks in an interactive prompt if an action touches that volume without a grant matching the signed binary.

## Why signing is required

On 2026-12-06, a read-only inspection of zakalwe's installed executable reported `Signature=adhoc`, `TeamIdentifier=not set`, and a designated requirement containing only its cdhash. The previous build/install recipe did not apply a Developer ID signature. A rebuild changes that hash. [Apple explains why ad-hoc identities change across versions and documents the Developer ID designated requirement](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements). This supports the signing diagnosis; it does not prove that every historical disk stall was a TCC prompt.

`build-worker.sh` now calls Boss's `sign-boss-app.sh sign-tool` after building. It uses the same certificate selection, team validation, private-key preflight and temporary-keychain cleanup as Boss. The identity is `com.brianduff.nativelink`, anchored to Apple's Developer ID chain and `BOSS_DEVELOPER_TEAM_ID`. It has hardened runtime and a secure timestamp, with no entitlement exceptions. No version, build hash or certificate fingerprint enters the designated requirement, so renewal within the same team keeps the identity.

Boss's app entitlements are empty; its JavaScript adapter has separate JIT exceptions that NativeLink does not need. Signing does not grant disk access. Boss notarizes its distributed app/installer via `notarytool` and staples the ticket; the locally built, privately copied NativeLink executable is signed but is not a notarized release artifact. Notarization and the TCC grant are separate. Do not remove quarantine or disable Gatekeeper if distributing the worker through a channel that requires notarization; use a notarized distribution package in that case.

## Build once, install on each Mac

Use the same `BOSS_DEVELOPER_ID_APPLICATION` and `BOSS_DEVELOPER_TEAM_ID` as the Boss release, from the trusted release configuration. Never infer the expected team from the incoming worker. [Boss signing setup](../../boss/docs/boss-app-signing.md) describes the certificate and secrets. For a manual build, the certificate/private key may already be in the login keychain, optionally selected by `BOSS_CODESIGN_KEYCHAIN`. Alternatively supply `BOSS_DEVELOPER_ID_P12_BASE64` and `BOSS_DEVELOPER_ID_P12_PASSWORD`; the signer imports them into a temporary keychain and removes it on exit. A missing or unusable identity fails the build with no unsigned replacement output. Never commit these values or share the private key with every worker.

Boss CI reads those same settings from Buildkite secrets via `.buildkite/steps/boss-signing-env.sh`, with the `.p12` required on pool hosts. The gated [worker release pipeline](release/README.md) also uses this build/signing recipe. Its Bazel subprocess does not receive the private-key/password variables. Only the build Mac needs signing credentials; the receiving Macs need the expected Team ID and the trusted checkout for verification.

```sh
# On the signing Mac, after configuring the Boss signing environment:
REPO=/absolute/path/to/mono
bash "$REPO/tools/remote-execution/nativelink/build-worker.sh" \
  --src "$HOME/nativelink-src" --out "$HOME/nativelink-1.8.6"
```

On each host, retain the previous verified signed build and its `nativelink.sha256` in a separate, versioned staging directory until the upgrade is validated; use that retained input with the installer for rollback.

Copy the resulting `nativelink` and `nativelink.sha256` together into a staging directory on each Mac. The digest is of the signed bytes. Check it with `shasum -a 256 -c /absolute/staging/nativelink.sha256` from that staging directory. Drain jobs before stopping a worker; don't interrupt active remote actions. Then, as the worker's login user:

```sh
REPO=/absolute/path/to/mono
export BOSS_DEVELOPER_TEAM_ID=<the same ten-character team as Boss>
launchctl bootout "gui/$(id -u)/com.brianduff.nativelink"
bash "$REPO/tools/remote-execution/nativelink/install-macos-worker.sh" \
  /absolute/staging/nativelink
```

For a first install there is no loaded job to boot out. The installer refuses a loaded LaunchAgent, copies to a private staging directory on the destination filesystem, runs `codesign --verify --strict` against the expected Developer ID requirement, checks the Team ID, identifier, hardened runtime, timestamp and exact stable designated requirement, then atomically replaces the executable. A verification failure leaves the previous binary intact. Use this installer for upgrades and rollback too; do not rename or copy an unverified binary directly into the live path. Roll back only to a previously verified signed build of a compatible store version.

## One-time grant and action responsibility

Every Mac in the fleet must carry a verified macOS disk/volume grant for the **installed Developer ID–signed** `~/nativelink/nativelink` executable, whether or not `NL_WORKER_DATA` is on an external SSD:

- On Macs with an external `/Volumes/*` disk attached (`anaplian`, `skaffen`, `arbitrary`, `determinist`, `rascal`, `zakalwe`), either **Full Disk Access** (`kTCCServiceSystemPolicyAllFiles`) or **Files & Folders → Removable Volumes** (`kTCCServiceSystemPolicyRemovableVolumes`) for `~/nativelink/nativelink` satisfies TCC.
- On Macs with no external disk currently attached (`gravitas`, `killingtime`), macOS cannot present a Removable Volumes prompt or create a Files & Folders entry, so provision **Full Disk Access** for `~/nativelink/nativelink` (`+`, then **Command-Shift-G** to select `/Users/brianduff/nativelink/nativelink`). That single grant survives future external-disk attachments as well as signed worker upgrades.

Run the [workstation grant helper](release/README.md#one-time-macos-disk-and-removable-volume-grant) (`controller.py grant-volume-access`) **after** the signed worker is installed at `~/nativelink/nativelink`. `tccd` keys standalone Mach-O disk permissions to `identifier_type=Path` (`/Users/brianduff/nativelink/nativelink`) **plus** the binary's designated code requirement (`csreq`). An old ad-hoc entry at the same path stores only that build's ad-hoc `cdhash` and does **not** carry over when replaced by the Developer ID–signed binary: `tccd` logs `Failed to match existing code requirement for subject /Users/brianduff/nativelink/nativelink` and blocks in `AUTHREQ_PROMPTING`. Keep Developer Tools and Local Network enabled as needed for compilation and hub connectivity. On anaplian (macOS 27.2.1) a system LaunchDaemon with `UserName=brianduff` still received EHOSTUNREACH under Local Network privacy, and only a root daemon connected, so the per-Mac GUI Local Network grant remains required for a new signing identity.

The plist's first program argument is the native executable, not a shell. `worker-macos.json5` launches actions through `action-env.sh`, which ends with `exec "$@"`; it does not start a separate launchd service or daemonize. These are ordinary descendants of NativeLink; [Apple documents that a process directly launching a helper is responsible for it](https://developer.apple.com/documentation/security/applying-launch-environment-and-library-constraints). The expected responsible process is therefore NativeLink, not the shell or compiler. Do not sign shell scripts or re-sign downloaded compilers with the worker identity, and do not grant Full Disk Access to a general-purpose interpreter. Source inspection alone cannot certify TCC attribution for every action or macOS version.

Every gated rollout now verifies this automatically in both `preflight` (once a signed baseline is installed) and post-install `deploy` (inside the automatic rollback block): a temporary user LaunchAgent (`com.brianduff.nativelink.volume-check.<uuid>`) runs the installed `~/nativelink/nativelink` on loopback and executes a local probe action that calls `TCCAccessPreflight` for `kTCCServiceSystemPolicyAllFiles` and `kTCCServiceSystemPolicyRemovableVolumes` before touching any `/Volumes/*` mount discovered via `diskutil list -plist external`. Because `TCCAccessPreflight` sends `preflight=yes`, an ungranted host fails closed immediately instead of opening a GUI dialog; once authorized, the same probe verifies `os.listdir` across every mounted external volume.

For manual spot-checks on a host with the job started by **launchd**, not Terminal (Terminal's own grant can mask problems):

```sh
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
/usr/bin/log stream --level debug --predicate 'subsystem == "com.apple.TCC"'
```

While the log stream is open, run normal remote builds that execute on this worker. Confirm the worker registers, actions complete, and no new prompt appears. Where TCC logs attribution, check that the responsible path is `~/nativelink/nativelink` and the accessing subprocess is the expected action tool. Compare `codesign -d -r-` output across upgrades; `volume_access.py` enforces that the installed binary and staged candidate have identical Developer ID designated requirements.

If a helper is attributed independently, stop that rollout and inspect the actual installed plist and helper launch chain. Restore the direct NativeLink launch and ordinary child execution if a wrapper/service was introduced. A genuinely separate native helper needs its own stable signed identity and explicit grant; do not broaden permissions for `/bin/bash`, disable TCC/SIP, edit the TCC database or run the worker as root.

### 2026-12-08 `determinist` / `arbitrary` / `rascal` incident diagnosis

On 2026-12-08, Buildkite build `33458` ([mono#4346](https://github.com/spinyfin/mono/pull/4346) merge-queue `mac-app-build` on `determinist-1`, `18:53:07`–`19:16:39` CST) stalled at `[1,206 / 1,206] no actions running` while there was a macOS Removable Volumes dialog naming `nativelink` on `determinist`:

1. **Action path touching `/Volumes/build-storage`:** Even though `NL_WORKER_DATA` was on internal `/System/Volumes/Data` on all eight Macs, `/private/var/tmp/bazel_darwin_ci_output_base` on `arbitrary`, `determinist`, and `rascal` was a symlink to external SSD `/Volumes/build-storage/ci-output-bases` (and `/Volumes/ssd/bazel/ci-output-bases` on `zakalwe`). Remote test actions using `boss_worker_processes` (`processes.py` with `workspace=None`) enumerated all UID 501 processes, found the host's resident Buildkite CI `bazel(mono)` daemon (`--output_base=/Volumes/build-storage/ci-output-bases/<hash>`), and opened `<output_base>/server/server.pid.txt` (`preflight=no`), attributed by `sandboxd` to `responsible = /Users/brianduff/nativelink/nativelink` (`com.brianduff.nativelink`). `processes.py` now ignores unowned foreign Bazel servers outside the target workspace/run tokens.
2. **Why pre-rollout Allow clicks did not cover rollout `33156`:** On `arbitrary` (`11:08:15` CST), `determinist` (`11:08:59` CST), and `rascal` (`11:10:03` CST), Removable Volumes prompts had been allowed 7–9 minutes **before** rollout `33156` (`11:17:24`–`11:18:08` CST; build `33274` had not run) replaced the old ad-hoc `~/nativelink/nativelink` with the signed `com.brianduff.nativelink` binary. Seconds after `33156` started, `tccd` logged `Failed to match existing code requirement for subject /Users/brianduff/nativelink/nativelink and service kTCCServiceSystemPolicyRemovableVolumes` and entered `AUTHREQ_PROMPTING` on all three hosts (`rascal` `11:18:16` `msgID=49193.5725`, `determinist` `11:18:34` `msgID=11502.7115`, `arbitrary` `11:19:03` `msgID=41889.2140`) until allowed at `19:15:42`–`19:18:09` CST. A denial-only search misses outstanding requests that have not returned a decision; the 3-hour denial search at `18:25` CST therefore does not exclude approval waits, which kernel watchdogs independently recorded. On `zakalwe`, the external output-base symlink was created at `12:26` CST (after `33156`), so its `12:34:59` CST prompt already recorded the signed requirement.
3. **Why `volume_exporter` missed `/Volumes/build-storage`:** `volume-health.json` on `arbitrary`, `determinist`, and `rascal` watched `~/nativelink/v1.8` and internal sibling `/Volumes/ssd`, omitting `/Volumes/build-storage` because `install-volume-probe.py` did not inspect `.ci.darwin.startup.bazelrc` or `diskutil list -plist external`. It now discovers both automatically.

#### Job correlation and limits of the diagnosis

All times below are CST on 2026-12-08. The prompt start times above establish an outstanding authorization request, not that every process on the filesystem stopped at that instant. Successful CI in the intervening hours and the local/remote compilation shown in the job logs contradict an eight-hour host-wide filesystem freeze. Cached operations and actions on other workers can progress while specific new authorization requests wait; the evidence does not establish exactly which operations were affected.

| Host / job                                                                                                          | Observed interval | Observed result                                                                                                                                                                                                                     |
| ------------------------------------------------------------------------------------------------------------------- | ----------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `rascal-2`, [build 33401](https://buildkite.com/flunge/mono/builds/33401#01a2581a-b992-478a-abf7-b1f1487fcf0b)      | 18:01:17–18:31:24 | Textual repository `git fetch origin refs/heads/*:refs/remotes/origin/* refs/tags/*:refs/tags/*` timed out; Bazel elapsed 1800.883 s, critical path 12.21 s, with 1193 action-cache hits, 92 disk-cache hits, and 9 remote actions. |
| `determinist-1`, [build 33432](https://buildkite.com/flunge/mono/builds/33432#01a2582d-fb53-46bb-a253-018987955a47) | 18:22:20–18:52:27 | Same Textual fetch timeout; Bazel elapsed 1800.832 s, critical path 237.65 s, with 1167 action-cache hits, 87 remote-cache hits, and 39 remote actions.                                                                             |
| `determinist-1`, [build 33458](https://buildkite.com/flunge/mono/builds/33458#01a2584a-2e57-47fc-9e57-551302c4893a) | 18:53:07–19:16:39 | Completed 57 s after the 19:15:42.688 Allow response; this is temporal correlation, not a per-process proof of the cause.                                                                                                           |

Read-only follow-up used `/opt/homebrew/var/log/buildkite-agent.log`, `bk job log <job> -p flunge/mono -b <build>`, and bounded `/usr/bin/log show --style compact --start ... --end ... --predicate ...` queries. For example, `eventMessage CONTAINS "watchdog expired"` on determinist at 18:25:00–18:25:03 reports Removable Volumes approval waits for PIDs 72637, 72517, 72635, 79412 and 71229, and an All Files wait for PID 57809. On rascal at 18:54:00–18:54:06 it reports Removable Volumes waits for PIDs 25841, 6581, 6630 and 6620, plus All Files waits for 87092 and 56063. These are concrete blocked approval requests before and around the reported 18:54 stall, but their watchdog messages do not identify the executable, path, or responsible process.

The hypothesis that the repeated 600 s Textual fetch attempts were waiting on external-volume file I/O is **unconfirmed**. The build logs place the repository under `/Volumes/build-storage/ci-output-bases/`, and the watchdogs prove concurrent approval waits, but no preserved Git PID stack or PID-to-job mapping ties those requests to these fetches. A network fetch timeout also remains possible. Similarly, the reported `ls: Interrupted system call` is consistent with interrupted blocking I/O but does not identify TCC as its cause. A prompt attributed to NativeLink cannot by itself prove that separately Buildkite-attributed Git/Bazel I/O was blocked by the same authorization request; this diagnosis does not assert that cross-process mechanism as fact.

The approximately 18:25 read-only `sqlite3 TCC.db` inspection is ruled out as the **start** of the incident: both the 11:18 prompt and build 33401's 18:01 start precede it. The bounded 18:20–18:30 unified-log search for `sqlite` found a sqlite3 process (PID 86087) at 18:29:00.829, and tccd logged entitlement lookup failures for that PID beginning 19:15:53.680, after Allow. That supports a delayed privacy inspection, but does not prove whether its read waited on authorization, a database lock, or another resource; a read-only query is not evidence that it held a writer lock. No retained stack establishes why that query hung. Establishing the missing per-fetch and sqlite wait chains requires contemporaneous PID stacks or a controlled attended reproduction; unattended reproduction would risk another prompt.

### Buildkite agent Full Disk Access on Macs with external volumes

Mac Buildkite agents run `/opt/homebrew/Cellar/buildkite-agent@3/<version>/bin/buildkite-agent`, which Homebrew installs in a version-specific Cellar directory with an ad-hoc signature. Upgrading `buildkite-agent@3` changes both the binary path and its `cdhash`, invalidating any prior `tccd` grant for the old Cellar executable.

To prevent an upgraded or ungranted `buildkite-agent` from raising a host-blocking Removable Volumes dialog when touching `/Volumes/build-storage` or `/Volumes/ssd`, both `volume_agent_hook.py` (pre-checkout/pre-command) and `.buildkite/steps/ci-env.sh` (`macos-removable-volumes-check.sh`) run `diskutil list -plist external` and `TCCAccessPreflight` before accessing `/Volumes/*` and disable Buildkite LaunchAgent respawn, gracefully disconnect the current agent, and fail the job if neither `kTCCServiceSystemPolicyAllFiles` nor `kTCCServiceSystemPolicyRemovableVolumes` is authorized. Whenever installing or upgrading `buildkite-agent@3` on a Mac with external storage, grant **Full Disk Access** to the active `/opt/homebrew/Cellar/buildkite-agent@3/<version>/bin/buildkite-agent` binary in System Settings → Privacy & Security → Full Disk Access before resuming agents. After fixing the grant, run `launchctl enable gui/$(id -u)/<label>` and `launchctl kickstart gui/$(id -u)/<label>` for every Buildkite label listed in `volume-health.json` (or `launchctl list` for the CI shell gate); verify a fresh preflight before accepting more jobs.

## Move zakalwe's data back to the SSD

Drain the worker, boot out the LaunchAgent and install the signed binary as above. Confirm `/Volumes/ssd` is the mounted external **APFS** disk with enough free space, writable by the worker user. Both `store` and `work` must stay on that same filesystem for clonefile. Do not create a replacement mount-point directory on the boot disk if the SSD is absent.

```sh
diskutil info /Volumes/ssd
df -h /Volumes/ssd
plutil -extract EnvironmentVariables.NL_WORKER_DATA raw -o - \
  "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
```

The current source on zakalwe is `~/nativelink-data/v1.8`. With the worker stopped, copy into a **new, empty staging directory** on the SSD; don't merge it into the old November store. The example deliberately refuses an existing staging path. Preserve any existing `/Volumes/ssd/nativelink/v1.8` under an unused backup name before promoting the copy.

```sh
mkdir /Volumes/ssd/nativelink/v1.8-migration
rsync -a "$HOME/nativelink-data/v1.8/" /Volumes/ssd/nativelink/v1.8-migration/
rsync -anrc --itemize-changes --delete "$HOME/nativelink-data/v1.8/" /Volumes/ssd/nativelink/v1.8-migration/
# The checksum dry-run must show no differences. If v1.8 exists, first move
# it to a unique backup path; do not overwrite an existing backup.
test ! -e /Volumes/ssd/nativelink/v1.8 && \
  mv /Volumes/ssd/nativelink/v1.8-migration /Volumes/ssd/nativelink/v1.8
plutil -replace EnvironmentVariables.NL_WORKER_DATA \
  -string /Volumes/ssd/nativelink/v1.8 \
  "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
plutil -lint "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
```

Leave the slot and store-cap settings unchanged. Refresh the [volume probe configuration](../README.md#mac-worker-volume-stalls) with the existing agent bazelrc paths, because it snapshots `NL_WORKER_DATA`. Grant access, bootstrap, and verify actual remote actions and TCC attribution as above. Only after that succeeds, remove the old **internal** `~/nativelink-data/v1.8` copy to reclaim space, after checking the exact path and the active plist. Do not delete either copy while actions are running. If validation fails, boot out and restore the old `NL_WORKER_DATA` value while diagnosing; retain both copies until recovery is verified.

## One-time Local Network access

The worker itself opens LAN connections to `rbe.local:50051` (CAS/client API) and `rbe.local:50061` (worker API). The release health client uses forwarded loopback ports, which does not remove the worker's Local Network permission requirement.

Keep the per-user `com.brianduff.nativelink` LaunchAgent in `gui/501`. On anaplian, macOS 27.2.1, the newly Developer ID–signed worker (team `6ZYE3S7J62`, identifier `com.brianduff.nativelink`, hardened runtime) failed hub connections with errno 65, “No route to host”. A hardware experiment using a throwaway non-Apple TCP probe found:

| Execution context                             | Effective user | Result                                         |
| --------------------------------------------- | -------------- | ---------------------------------------------- |
| User LaunchAgent, `gui/501`                   | 501            | Blocked, errno 65                              |
| System LaunchDaemon                           | root           | Allowed; port 50051 returned `HTTP/1.0 200 OK` |
| System LaunchDaemon with `UserName=brianduff` | 501            | Blocked, errno 65                              |

Only root escaped this privacy restriction. Running workers as root is rejected, so changing to a user-account LaunchDaemon would not solve it. The selected procedure is one Local Network grant per Mac for the signed worker identity.

Follow the [one-time grant command](release/README.md#one-time-local-network-grant) from your workstation while viewing each Mac's screen. It verifies and executes the signed candidate from the immutable staged release directory, using a temporary LaunchAgent in the worker's GUI domain. Click Allow, then press Enter when requested; success proves that this signed binary can open a TCP connection to the hub. It leaves the production worker running and cleans up the temporary job even when interrupted. A plain SSH child, `nc`, an Apple tool or a separately signed probe cannot prove permission for the worker identity.

Developer ID signing stabilizes the designated requirement across releases: the same team and `com.brianduff.nativelink` identifier should keep the grant, unlike ad-hoc builds whose cdhash identity changes on rebuild. This persistence is an expectation, not a substitute for verification: every rollout checks the actual candidate on every Mac before any drain, with no skip flag and a bounded 15-second retry window. The Local Network prompt and the removable-disk grant above are independent. Future identity changes may need another grant.

### Developer Tools first-execution measurement

On 2026-12-08, unique ad-hoc copies of a freshly built `int main(void) { return 0; }` binary and of the 66 MB worker executable were timed from first exec to second exec. `syspolicyd` still ran `GK performScan` / XProtect on first exec when Developer Tools was **allowed** (Boss.app on `brians-laptop`, `Mac14,6`, macOS 27.0.1, `tccd` `authValue=2`) and when it was **denied** (`sshd` on `anaplian`, macOS 27.2.1, `kTCCServiceDeveloperTool does not allow prompting; returning denied`). The children still ran in both cases.

| Parent / TCC result                                                            | Binary                   | Median first exec | Median second exec |
| ------------------------------------------------------------------------------ | ------------------------ | ----------------- | ------------------ |
| Boss.app on `brians-laptop` (`Mac14,6`, macOS 27.0.1), Developer Tools allowed | tiny ad-hoc              | 41 ms             | 6 ms               |
| `sshd` on `anaplian` (macOS 27.2.1), Developer Tools denied                    | tiny ad-hoc              | 21 ms             | 3 ms               |
| Boss.app on `brians-laptop` (`Mac14,6`, macOS 27.0.1), Developer Tools allowed | 66 MB ad-hoc worker copy | 527 ms            | 10 ms              |
| `sshd` on `anaplian` (macOS 27.2.1), Developer Tools denied                    | 66 MB ad-hoc worker copy | 416 ms            | 12 ms              |

These two machines and parent processes are not a paired A/B of the signed worker (live workers were still ad-hoc at measurement time), and the allowed case was not faster. First-exec cost is dominated by XProtect scanning a new inode; the Developer Tools grant did not skip that scan for these binaries. Because there is no demonstrated first-exec benefit, the one-time `grant-local-network` helper does not add a Developer Tools grant step. Re-evaluating it requires a paired with/without measurement on one Mac using a signed NativeLink worker launching fresh binaries.

### Embedded metadata and unresolved grant persistence

A subsequent on-screen test on anaplian used the signed staged release `33015-d241bc57baf6fd3c06ad14835b17c73c32197081` under a temporary `gui/501` agent. Its worker endpoint deliberately targeted the hub client port, where it could not register. Clicking Allow twice created two additional enabled `nativelink` entries in Local Network settings, yet every connection still failed with errno 65, even after fresh starts. The removable-volume grant worked. Inspection found `Info.plist=not bound` and no `__TEXT,__info_plist`; a separate read-only inspection confirmed a nonzero arm64 LC_UUID. Follow-up inspection on 2026-12-07 identified the cause: macOS looks up the executable LC_UUID before its signing identifier. A UUID previously associated with plain `nativelink` caused Allow to be saved under that stale identifier instead of `com.brianduff.nativelink`. The helper now rejects such UUID collisions before prompting and verifies the exact saved rule after Allow. A separate release change supplies a unique UUID. A process that exits immediately after denial can also disappear before nehelper resolves its identity, so both probe variants and the real candidate retry for at least 15 seconds; Apple tracks that issue as FB16131937 in TN3179.

[Apple TN3179](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy) specifies an embedded Info.plist for standalone executables that need a Local Network usage description, and calls out valid signing and unique executable UUIDs. The build recipe now links `macos-worker-info.plist` as `__TEXT,__info_plist` before signing, with the stable bundle identifier, name and usage description. Its full contents are a declared Bazel input; metadata changes also select a new prepared source recipe. Build-time and candidate preflight checks require the metadata and a nonzero arm64 UUID. No entitlement exception or changed service model is involved. This implements Apple's metadata guidance; successful persistent grants still need the hardware comparison below.

### Owner-run identity comparison

This experiment needs a person to click Allow on anaplian. It does not stop, replace or register a production worker. Remove stale plain `nativelink` permission rows when the helper reports them; do not use sudo or treat an enabled settings row as a successful test. The two small binaries use the same TCP code and Developer ID identifier; only the metadata variant links the plist. Both must establish a real connection, and the helper then checks again in a fresh LaunchAgent. If the bare variant fails and the metadata variant succeeds repeatedly, that supports the missing-plist hypothesis. If both fail, preserve the output and settings observations; retain the saved-rule and UUID diagnostics and keep production preflight failing. If both succeed, the missing-plist hypothesis is not isolated by this experiment.

From the repository root on a Mac with the Developer ID signing key available:

```sh
bazel build --remote_download_outputs=toplevel //tools/remote-execution:local_network_probe_bare //tools/remote-execution:local_network_probe_metadata
comparison="$(mktemp -d)/local-network-comparison"
mkdir -p "$comparison/bare" "$comparison/metadata"
cp bazel-bin/tools/remote-execution/local_network_probe_bare "$comparison/bare/nativelink"
cp bazel-bin/tools/remote-execution/local_network_probe_metadata "$comparison/metadata/nativelink"
cp tools/remote-execution/nativelink/release/local_network.py tools/remote-execution/nativelink/release/macho_uuid.py tools/remote-execution/nativelink/release/identity_comparison.py "$comparison/"
cp tools/boss/installer/sign-boss-app.sh tools/boss/installer/sign-standalone-tool.sh "$comparison/"
export BOSS_DEVELOPER_TEAM_ID=6ZYE3S7J62
export BOSS_DEVELOPER_ID_APPLICATION='Developer ID Application: Brian Duff (6ZYE3S7J62)'
for variant in bare metadata; do
  bash tools/boss/installer/sign-boss-app.sh sign-tool "$comparison/$variant/nativelink" com.brianduff.nativelink
  codesign -d -r- -vv "$comparison/$variant/nativelink"
  xcrun dwarfdump --uuid "$comparison/$variant/nativelink"
done
ssh -o StrictHostKeyChecking=yes brianduff@anaplian 'mkdir -p /Users/brianduff/nativelink/network-comparison'
scp -o StrictHostKeyChecking=yes -r "$comparison/." brianduff@anaplian:/Users/brianduff/nativelink/network-comparison/
```

Check that both designated requirements contain the same identifier and team and both UUIDs are nonzero and distinct. From the workstation, while viewing anaplian's screen, run these individually and save each terminal result (a failed bare run is expected evidence, not a reason to skip the metadata run):

```sh
ssh -t -o StrictHostKeyChecking=yes brianduff@anaplian 'python3 -B /Users/brianduff/nativelink/network-comparison/identity_comparison.py bare --team 6ZYE3S7J62'
ssh -t -o StrictHostKeyChecking=yes brianduff@anaplian 'python3 -B /Users/brianduff/nativelink/network-comparison/identity_comparison.py metadata --team 6ZYE3S7J62'
ssh -t -o StrictHostKeyChecking=yes brianduff@anaplian 'python3 -B /Users/brianduff/nativelink/network-comparison/identity_comparison.py metadata --team 6ZYE3S7J62'
```

Record whether a prompt appears each time, whether it creates another settings entry, and whether the command reports two successful connections with exit status zero. The comparison helper deliberately permits the bare test fixture; it is separate from production preflight, which always checks the candidate's signature, metadata and connection. Finally build/stage the actual signed NativeLink release and run the [grant helper](release/README.md#one-time-local-network-grant) twice against that exact candidate. Both runs must succeed; fixture success alone is not sufficient. Subsequent real signed releases must continue passing the normal preflight to demonstrate persistence across releases.
