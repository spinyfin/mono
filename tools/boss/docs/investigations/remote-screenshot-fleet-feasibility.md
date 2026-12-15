# Remote screenshot fleet feasibility

- Date: 2026-12-15 UTC (2026-12-14 America/Chicago).
- Status: baseline evidence collected; complete feasibility verdict blocked on missing measurements.
- Related design: [Remote screenshots](../designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md).
- Evidence: [Buildkite build 36907](https://buildkite.com/flunge/mono/builds/36907), commit `3e8acb7ac8a2e4a026600a1b6a918a1c8695984e` on `main`.
- Approval: Buildkite records Brian Duff unblocking the fleet step at 2026-12-15 04:37:25.322 UTC.
- Owner completion summary: all eight baseline probes passed; reboot, lock/sleep, emulator installation, and privacy-grant actions were **skipped on every host**.

The approved probe demonstrates one isolated Boss self-rendered capture and exact-path LaunchServices removal on every inventory Mac. It does not demonstrate production readiness or the future signed helper's permissions.

## Verdict

**Baseline capture and exact-path unregister: PASS, 8/8 hosts. Full feasibility: UNVERIFIED.** Required cold/warm build pairs, named-state captures, full log byte counts, and retained images are absent from the supplied evidence. These gaps require additional measurement artifacts; no new probe run or owner host action was initiated for this report.

All sessions reported locked. Under the design's existing unlocked-session admission rule, **zero of these eight observations qualifies a host as ready**, despite successful in-process Boss captures. This result does not justify weakening that rule for generic window capture.

## Method and provenance

Read the completion summary for “Run the gated fleet capture feasibility probe and do the owner-only host steps,” then retrieve build 36907 metadata, its Boss build log, `summary.json`, all eight host JSON artifacts, and the bundle checksum sidecar. The build and fleet jobs both exited 0; the fleet job ran from 04:37:26.078 to 04:42:04.071 UTC. The report timestamps below mark collection completion, not simultaneous snapshots of the fleet.

Artifact root:

```text
capture-feasibility-artifacts/36907-3e8acb7ac8a2e4a026600a1b6a918a1c8695984e/
```

The eight `reports/hosts/<host>.json` files exactly match the `darwin-arm64` entries in [hosts.json](../../../remote-execution/nativelink/release/hosts.json) at the source revision. Each downloaded file's byte length and SHA-1 matched Buildkite's artifact metadata. Diziet is a Linux inventory entry, outside this Mac cohort; no claim about its reachability is needed.

The published `Boss.zip` is **1,467,136,221 bytes**. Its sidecar reports SHA-256 `6363a5a15733c5b41dd81730a3d81c002b04c27702a173c1a908adc28d52bbe9`. The archive itself was not downloaded or independently hashed for this analysis; these are artifact provenance values, not a new integrity attestation.

Reproduce retrieval with the installed Buildkite CLI:

```sh
bk build view 36907 -p flunge/mono -o json
bk artifacts list 36907 -p flunge/mono -o json
bk artifacts download <artifact-uuid-from-list>
bk job log 01a277fb-cdd2-4702-bde1-a101648ba830 -p flunge/mono -b 36907 --no-timestamps
```

The UUID download creates an `artifact-<uuid>` directory. Inspect nested host fields as well as the summary: `driver_status: ok` does not imply that tool-version probes succeeded. The earlier [build 36887](https://buildkite.com/flunge/mono/builds/36887) is not the evidence run named in the completed prerequisite, and its pending-approval draft findings are superseded here.

## Per-host baseline

Every row has measured console user `brianduff`, UID 501, matching the probe user; `gui/501` reports an active Aqua session and `screen_locked: true`. Every host has one online main display, no mirroring, a 1920×1080 logical desktop, and 60 Hz refresh. The snapshot is evidence of reported lock state, not an owner-performed lock transition.

| Host        | Collected UTC | Display pixels / scale | Color profile                  | Boss PNG pixels | Capture result |
| ----------- | ------------- | ---------------------- | ------------------------------ | --------------- | -------------- |
| anaplian    | 04:38:30      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |
| skaffen     | 04:38:55      | 3840×2160 / 2×         | Screen Sharing Virtual Display | 2120×1360       | Pass           |
| arbitrary   | 04:40:19      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |
| determinist | 04:40:41      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |
| rascal      | 04:41:04      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |
| zakalwe     | 04:41:27      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |
| gravitas    | 04:41:45      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |
| killingtime | 04:42:03      | 1920×1080 / 1×         | sRGB IEC61966-2.1              | 1060×680        | Pass           |

All hosts report locale `en_US`, language `en-US`, time zone `America/Chicago`, Dark appearance, and automatic appearance switching enabled. Fonts were not inventoried. Skaffen's display name is also “Screen Sharing Virtual Display”; the others report `spdisplays_display`. Connection types are null, so those names do not establish physical monitors or emulators.

Skaffen is a different render profile and must not substitute silently for a 1× host in a before/after comparison. Matching the other reported fields does not establish identical fonts or future appearance: automatic appearance switching remains enabled.

All power snapshots report `sleep 0`, `displaysleep 10`, and `autorestart 1`. Anaplian additionally reports sleep prevented by caffeinate; skaffen by powerd, screensharingd and caffeinate; determinist by java. These settings and assertions do not prove sleep recovery, automatic login, or display persistence.

## Tool versions and provisioning

Every host reports macOS **27.2.1 (26B131)**, Xcode **27.2 (27B52)** with developer directory `/Applications/Xcode-27.2.0.app/Contents/Developer`, and Bazel **9.3.3** from `/opt/homebrew/bin/bazel`. These strings are transcribed from the JSON without normalizing the version/build pairing.

| Host        | jj version | Cube version probe                                                   |
| ----------- | ---------- | -------------------------------------------------------------------- |
| anaplian    | 0.41.0     | Failed: `/Users/brianduff/bin/cube --version` timed out after 15.0 s |
| skaffen     | 0.41.0     | Failed: `cube not found on PATH`                                     |
| arbitrary   | 0.47.1     | Failed: `cube not found on PATH`                                     |
| determinist | 0.47.1     | Failed: `cube not found on PATH`                                     |
| rascal      | 0.47.1     | Failed: `cube not found on PATH`                                     |
| zakalwe     | 0.46.0     | Failed: `cube not found on PATH`                                     |
| gravitas    | 0.48.0     | Failed: `cube not found on PATH`                                     |
| killingtime | 0.48.0     | Failed: `cube not found on PATH`                                     |

All jj lookups used `/opt/homebrew/bin/jj`. Anaplian's Cube output begins `From github.com:spinyfin/mono`; that is not a version. The other failures establish lookup failure in the probe's search path, not absence from the entire machine. No successful Cube lease/build/release cycle was measured. The design already requires installing or verifying pinned Cube, jj and Bazel versions through release tooling; a green driver summary cannot satisfy that requirement.

## Timings and artifact sizes

Each host ran **one default Boss `--capture-to` invocation**, with no named-state sequence. All reported exit code 0, no timeout, a PNG with readable dimensions and a recorded SHA-256, and empty stdout/stderr tails.

| Host        | Stage ms | Capture ms | Stage + capture ms | PNG bytes | Host JSON bytes | Driver ms |
| ----------- | -------: | ---------: | -----------------: | --------: | --------------: | --------: |
| anaplian    |      557 |       3574 |               4131 |     98453 |           14258 |     41485 |
| skaffen     |      562 |       3676 |               4238 |    298068 |           24088 |     24194 |
| arbitrary   |      404 |       3094 |               3498 |    105561 |           21265 |     84483 |
| determinist |      484 |       3073 |               3557 |    112470 |            8133 |     21555 |
| rascal      |      723 |       3281 |               4004 |    100960 |           25857 |     22276 |
| zakalwe     |      825 |       3501 |               4326 |     97838 |           21266 |     23779 |
| gravitas    |      341 |       3028 |               3369 |    116265 |           23151 |     17375 |
| killingtime |      402 |       3007 |               3409 |    108495 |           27320 |     17445 |

`capture_ms` includes launch, termination polling and bootout; `stage_ms` measures bundle extraction. Their sum excludes subsequent LaunchServices cleanup. Driver duration includes remote transfer and probing and is not capture time. Arbitrary's 84.483 s driver duration is observed; the artifacts do not isolate its cause.

The shared Boss build ran on determinist, with **55.745 s Bazel elapsed time** and **78.820 s build-job wall time**. Bazel reported 435 action-cache hits, 494 disk-cache hits, 3 internal actions and 5 remotely executed actions. The separate 1.231 s setup build is not the Boss build. This is a cache-assisted build, **not a measured cold build or a controlled warm repeat**.

| Required measurement          | Result and limitation                                                           |
| ----------------------------- | ------------------------------------------------------------------------------- |
| Cold build                    | Unverified: no cold observation with documented cache conditions supplied       |
| Warm repeat                   | Unverified: no same-source, same-agent repeat supplied                          |
| Named-state captures          | Unverified: only the single default launch above was measured                   |
| App log sizes                 | Full file byte counts absent; each retained stdout/stderr tail contains 0 bytes |
| Image correctness             | Unverified: PNG files were deleted after metadata collection and not uploaded   |
| Recovery and concurrent peaks | Unverified: no restart, hang, cancellation or concurrent workload in this run   |

The empty log tails do not establish whether each file existed or supply a measured full-file size. JSON artifact sizes are report sizes, not app log sizes. PNG metadata validates neither the complete image nor the expected UI.

Observed maxima are 3.676 s capture, 298,068 PNG bytes, and 5.734 s for the recorded LaunchServices operations below. They are single-run baseline observations, not production margins for the design's candidate two-hour build, two-minute state and one-minute cleanup limits. Preserve Bazel caches when collecting further samples; neither cache busting nor calling this cache-assisted build “cold” would supply valid evidence.

## Exact LaunchServices unregister and readback

The procedure in [probe.py](../../../capture-service/feasibility/probe.py) succeeded on every Mac for bundle identifier `dev.spinyfin.bossmacapp`:

1. Extract Boss into a probe-owned temporary directory, resolve its canonical bundle path, and read `CFBundleIdentifier` from `Info.plist`.
2. Launch the staged executable using a transient `launchctl bootstrap gui/501` job, a private socket, `BOSS_ENGINE_AUTOSTART=0`, and no `BOSS_EVENTS_SOCKET`. After capture, boot out the exact job label.
3. Run the executable below with `-dump`. Parse bundle records by path and identifier; record the probe path's presence and all other paths sharing the bundle identifier.
4. If the target is absent, run `-f <canonical-probe-bundle-path>` and repeat `-dump` to establish presence. This fallback was **not exercised**: all eight paths were already registered.
5. Run `-u <canonical-probe-bundle-path>`, never a bundle-identifier removal or database reset.
6. Run `-dump` again. Require a successful read, absence of the exact raw/canonical target path, and preservation of every unrelated same-identifier path observed before removal.
7. Delete the probe-owned directory and check its absence. Separately inspect the hub's remote staging cleanup result.

```text
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
```

For example, anaplian's canonical target was:

```text
/private/var/folders/f4/g45hbwnn4pj45y62sj4q9hvm0000gn/T/boss-capture-probe-ao4_to3h/staged/Boss.app
```

These historical paths are evidence, not paths to reuse. For every host, `registered_before_unregister`, `absent_after_unregister`, `other_bundle_id_paths_preserved` and `ok` were true, `unregister_rc` was 0, and both error fields were null.

| Host        | Other same-ID paths before → after | Dump before ms | Unregister ms | Readback ms | Sum ms |
| ----------- | ---------------------------------: | -------------: | ------------: | ----------: | -----: |
| anaplian    |                            29 → 29 |           2074 |            11 |        3649 |   5734 |
| skaffen     |                            76 → 76 |           2310 |            11 |        2134 |   4455 |
| arbitrary   |                            63 → 63 |           1664 |             7 |        1597 |   3268 |
| determinist |                              0 → 0 |           1592 |             6 |        1560 |   3158 |
| rascal      |                            85 → 85 |           1638 |             7 |        1610 |   3255 |
| zakalwe     |                            63 → 63 |           2121 |             8 |        2076 |   4205 |
| gravitas    |                            72 → 72 |           1761 |             9 |        1729 |   3499 |
| killingtime |                            92 → 92 |           1914 |            12 |        1899 |   3825 |

The readback preserved the actual path sets, not just their counts. Determinist had no unrelated same-ID records, so its preservation check is vacuous. A registration's presence says nothing about whether its path still exists; the probe did not remove historical registrations.

All eight jobs exited and bootout returned 0; probe directory removal and absence readback succeeded; hub envelopes reported `remote_staging_cleaned: true`, with no cleanup errors. The latter records successful remote removal, without a separate absence readback. There is no post-bootout service lookup, descendant-process census, Cube lease exercise, or crash recovery test. Direct staged-executable launch also does not exercise rules_apple launcher-created copies. These results verify the narrow procedure, not the future service's complete cleanup invariant.

## Premise verdicts

“Pass” is limited to the observation stated. “Fail” denotes an observed unmet readiness condition, not an inferred architectural impossibility. “Unverified” denotes absent evidence or an explicitly skipped action.

| Premise                                                      | Verdict                         | Basis                                                                                      |
| ------------------------------------------------------------ | ------------------------------- | ------------------------------------------------------------------------------------------ |
| Intended console user and Aqua session exist                 | Pass, 8/8                       | Matching brianduff/501 and active Aqua                                                     |
| Current sessions meet unlocked production admission          | Fail, 8/8 snapshots             | Every report says locked; retain the design's refusal rule                                 |
| An online display supports baseline Boss self-render         | Pass, 8/8                       | One online display and successful capture per host                                         |
| Fleet render profiles are interchangeable                    | Fail as a blanket assumption    | Skaffen is 2× with a different profile; design already requires compatible-profile routing |
| Complete reproducible render profile is known                | Unverified                      | Fonts absent; automatic appearance switching enabled                                       |
| Real Boss emits a PNG in the baseline session                | Pass, 8/8                       | Exit 0, measured bytes/dimensions/hash; visual correctness remains unverified              |
| Pinned Cube/toolchain is ready for leased jobs               | Fail for current Cube discovery | Seven missing lookups and one timeout; no lease/build/release exercise                     |
| GUI/display and automatic login return after reboot          | Unverified                      | Owner skipped reboot on every host                                                         |
| Lock/sleep transitions and recovery are handled              | Unverified                      | Owner skipped transitions; a reported locked snapshot is narrower evidence                 |
| Required physical display/emulator persists                  | Unverified                      | Owner skipped emulator work and reboot; connection types unknown                           |
| Actual signed helper has required privacy grants             | Unverified                      | Owner skipped grants; generic helper was not exercised                                     |
| Exact-path unregister plus readback succeeds                 | Pass, 8/8                       | Target present before, absent after; unrelated sets preserved                              |
| Normal probe bootout and temporary directory cleanup succeed | Pass, 8/8                       | Exit/bootout 0 and directory absence checks; hub removal limitation above                  |
| Service cleanup survives crashes and releases leases         | Unverified                      | Outside the single normal probe path                                                       |
| Proposed time/size ceilings have measured production margins | Unverified                      | Cold/warm, state, full log, concurrency and recovery evidence missing                      |

No Apple utility's permissions, nor Boss's in-process rendering success, proves Screen Recording, Accessibility, Apple Events, Developer Tools or Local Network grants for the future signed helper/service identity.

## Design implications and evidence needed

The negative readiness observations fit requirements already present in the design: reject locked sessions, route only between compatible render profiles, and install/verify pinned tools. They do not establish a need for a different GUI isolation architecture. This report does not amend or waive those requirements, and the baseline pass must not be used as production-readiness approval.

Completion is blocked on measurement artifacts beyond the explicitly skipped owner actions. Supply approved build numbers and artifacts with documented first-build/cache conditions and a same-source warm repeat; named-state timings and retained PNG evidence; full stdout/stderr file byte counts; and enough phase timing to evaluate the proposed limits. The existing probe does not emit several of these fields, so rerunning it unchanged cannot close every gap.

Follow-on probe changes should record log existence and byte counts before deletion, retain bounded PNG evidence, identify requested states, and separate build/cache and cleanup measurements. Keep those code changes separate from this report. Any later evidence that requires changing the design's architecture or readiness policy must amend the design before dependent implementation proceeds.

Reboot, lock/sleep, emulator and privacy actions remain explicitly **skipped/unverified for anaplian, skaffen, arbitrary, determinist, rascal, zakalwe, gravitas and killingtime**. No request to repeat those owner decisions is implied by the missing-measurement request.
