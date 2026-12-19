# Remote screenshots: fleet GUI sessions own capture and verified cleanup

- Date: 2026-12-14
- Status: proposed; no service or host changes implemented
- Provenance: remote screenshot service requirements and worker CLI addendum, 2026-12-14
- Code baseline inspected: `63eccd29` on `main`
- Related guidance: [worker evidence](worker-screenshot-evidence-attachments.md), [process teardown](../run-process-teardown.md), [fleet release](../../../remote-execution/nativelink/release/README.md)

Move GUI execution to the CI Macs, with one capture job owning a host's GUI session until cleanup is verified. Workers use `boss capture`; the engine routes authenticated requests, and an unavailable service never silently launches an app on the owner's laptop.

## Verdict

Use an independent Rust gRPC service and a small signed macOS capture helper, deployed to every fleet Mac through the existing release and fleet installation tooling. Keep routing in an engine-owned library with no dependency on Boss hub/spoke protocols. Support both immutable remote commits and explicit uploads of unpublished workspace changes, so before/after evidence does not require pushing an unvalidated PR.

## Goals

- Capture the real Boss UI and other GUI binaries on fleet Macs, with named screenshots, logs, exact source provenance, and actionable failures returned to the worker's workspace.
- Remove routine capture windows, Gatekeeper dialogs, and hanging capture processes from the owner's laptop.
- Accept a repository and branch or commit, build instructions, launch arguments, state-driving instructions, requested outputs, and deadlines.
- Release every Cube lease and remove job-owned processes, fixtures, temporary bundles, and LaunchServices registrations after success, error, cancellation, timeout, or restart. Do not admit the next job while cleanup is uncertain.
- Install and update all fleet Macs, preserving Bazel caches and existing CI execution capacity; skip unhealthy hosts.
- Make `boss capture` the documented worker path, with engine-owned fleet credentials and explicit local fallback only after remote unavailability.

## Non-goals

- Redesigning hub/spoke, remote worker scheduling, or NativeLink execution. Existing terminal-pane capture is unrelated to app screenshots.
- A public arbitrary-code execution service, untrusted fork CI, whole-desktop recordings, video, interactive remote desktop, or a new general UI automation language.
- A new screenshot gallery or GitHub upload system. Returned images continue through `boss attach` and the current evidence policy.
- Pixel equality across macOS releases, fonts, display scales, or different hardware. Reproducible source identity is not equivalent to pixel reproducibility.
- Solving Gatekeeper on the owner's machine or bypassing TCC, signing, XProtect, or Bazel caching.

## Evidence and method

This design selects an architecture from repository inspection. It does **not** claim to have tested the fleet, reproduced the laptop incident, or compared protocol performance. The first two implementation entries validate the selected GUI/session and cleanup assumptions: one lands a read-only fleet probe run by an owner-approved Buildkite job, because workers cannot reach the fleet Macs directly, and the next runs it and records the results. Together they are a feasibility gate before the dependent implementation starts, not a comparative study that can retroactively prove this is the best architecture.

The reported incident observed 17 verification dialogs in two hours, 1,128 registered bundle copies, and two captures still running after about 70 minutes. Those are supplied diagnosis results, not measurements repeated here. The diagnosis identifies the rules_apple launcher creating a fresh `$TMPDIR/bazel_temp.*` bundle per run; the design also avoids that launcher during normal captures by materializing the Bazel-built app itself.

| Repository evidence                                                                                                                                                                                                                                                                                                                                              | Consequence for the design                                                                                                                                                              |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`BOSS.md`](../../../../BOSS.md) currently teaches local `bazel run` plus isolated engine settings and `boss attach`.                                                                                                                                                                                                                                            | Replace the capture recipe while retaining fixture isolation and attachment handling. Update all competing guidance in the same PR.                                                     |
| [`BossCapture.swift`](../../app-macos/Sources/BossCapture.swift) uses in-process `cacheDisplay`, accepts output, appearance and size options, and documents no screen-recording grant for that path.                                                                                                                                                             | Boss's self-rendered PNG path remains the default adapter. Do not require Screen Recording merely because a job produces an image.                                                      |
| [`hosts.json`](../../../remote-execution/nativelink/release/hosts.json) lists eight `darwin-arm64` hosts: anaplian, skaffen, arbitrary, determinist, rascal, zakalwe, gravitas, killingtime. Five other entries are Linux.                                                                                                                                       | Derive the Mac deployment and router inventories from this file, not another hand-maintained host list. This is repository inventory, not evidence that all eight are currently ready.  |
| NativeLink's [release controller](../../../remote-execution/nativelink/release/controller.py), [installer](../../../remote-execution/nativelink/release/install.py), and [signing guide](../../../remote-execution/nativelink/macos-worker-signing.md) already stage immutable releases, verify signatures, use GUI LaunchAgents, drain, recover, and roll back. | Reuse that deployment machinery with a separate capture service identity and health check. Existing privacy grants do not establish grants for a different signed executable.           |
| [`tools/release`](../../../release/src/commands.rs) already provides prepare/upload/publish/download and checksum verification; [release-release.sh](../../../../.buildkite/steps/release-release.sh) shows product build integration.                                                                                                                           | Add a product release manifest and thin build step. Do not implement another version resolver, GitHub downloader, or signature verifier.                                                |
| [`cube/src/cli.rs`](../../../cube/src/cli.rs) exposes lease, heartbeat, release, listing, and `workspace goto --revision`; [`paths.rs`](../../../cube/src/paths.rs) supports `CUBE_DATA_DIR`.                                                                                                                                                                    | Use a service-owned Cube pool, existing CLI JSON contracts, and explicit ownership records. No Boss or Cube database access is needed.                                                  |
| [`workspace_procs`](../../../../lib/rust/workspace_procs/src/lib.rs) and [process teardown](../run-process-teardown.md) handle descendants, reparented processes, PID reuse, and workspace output bases. Cube release reports survivors and can still free the lease.                                                                                            | Reuse identity-based cleanup; process-group killing and a successful Cube exit code alone cannot establish cleanliness. Keep the entire service host unavailable on unresolved cleanup. |
| [`protocol-spoke/BUILD.bazel`](../../protocol-spoke/BUILD.bazel) already generates tonic/prost services with the shared Bazel toolchain. [`host-execution`](../../engine/host-execution/src/workspace.rs) and [`spoke-credentials`](../../spoke-credentials/src/lib.rs) import spoke types.                                                                      | Reuse code generation and low-level libraries, but not those spoke-specific orchestration/enrollment contracts.                                                                         |

No inspected source establishes that every fleet Mac has a usable unlocked display, the necessary capture grants, or a working path-specific LaunchServices cleanup procedure. Those are missing decisions and evidence, not presumed lost documentation.

## Alternatives considered

| Approach                                               | Why it is not selected                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Keep local capture and stabilize the app path/signing  | This can reduce verification work and is appropriate for an explicitly chosen local session. It cannot meet the requirement that routine UI windows and hangs occur away from the owner's desktop. Existing local capture remains a deliberate fallback.                                                                                                                                                                                                           |
| Submit each screenshot as a Buildkite job              | Buildkite already runs builds and releases and supplies logs/artifacts, so this is viable. It would require mapping every request to a pipeline/build and queue identity; the requested per-host capture lifecycle, low-overhead worker command, and cancellation/recovery still need a host runner. Use Buildkite for releases and fleet acceptance instead of making it the screenshot RPC transport. No unmeasured latency claim is needed to reject it for v1. |
| Run captures as ordinary NativeLink/Bazel test actions | NativeLink is the established build executor and remains the build/cache path. A shared interactive GUI session, TCC identity, and job-owned LaunchServices cleanup are not declared hermetic test inputs today. Adding that contract to remote execution would couple this feature to its scheduler and sandbox; the separate service makes that resource explicit. Real unit/integration tests still run with `bazel test`.                                      |
| Extend Boss hub/spoke                                  | It has gRPC, credentials, journals and remote execution, but its current capture is terminal-pane content and its executor carries worker/run semantics. Reusing those wire types would couple screenshots to a system explicitly excluded from this change. Independent transport/process utilities remain reusable.                                                                                                                                              |
| REST with JSON and separate artifact endpoints         | Viable and consistent with the existing attachment HTTP server. Here both peers are controlled Rust programs and requests include upload/download streams, typed jobs, cancellation and compatibility. gRPC reuses the repo's tonic/prost toolchain and gives one typed contract. REST's browser/curl advantage matters for the attachment gallery, not this engine-to-fleet channel.                                                                              |
| GraphQL                                                | Useful for graph-shaped reads; this workload is a bounded job lifecycle plus binary streams. It would need additional upload/download and subscription conventions without a graph query requirement.                                                                                                                                                                                                                                                              |

## Chosen approach

### Boundaries and ownership

```mermaid
flowchart TD
    worker["Worker workspace: boss capture"]
    engine["Boss engine: worker authorization and capture router"]
    fleet["Selected fleet Mac: service and independent watchdog LaunchAgents"]
    app["Real app and optional signed GUI helper"]
    artifacts["Validated PNGs, logs and manifest"]
    output["Worker workspace: .boss-captures/&lt;request&gt;/"]
    attach["boss attach"]
    worker -->|Authenticated worker connection; bounded source/result chunks| engine
    engine -->|Independent capture.v1 gRPC; mutual TLS| fleet
    fleet -->|Dedicated Cube pool; cached Bazel build; tracked runner| app
    app --> artifacts
    artifacts -->|Verified cleanup, then download through engine| output
    output --> attach
```

Use `tools/capture-service/` for the service and job spool, with a lower-level `protocol/` crate for generated bindings/plan types, a distinct `runner/` crate for process/workspace lifecycle and `macos/` for the small Swift helper. The service depends on protocol and runner; runner depends only on protocol and general utilities, never on the service. Use `tools/boss/capture-client/` for the engine-independent gRPC client/router. The engine is its consumer; the library must not import engine state, worker types, or spoke protocols. Configure endpoints and client identity from the engine at startup and reload them on configuration/credential change.

Run the service as the inventory's existing CI login user in `gui/<uid>`, at a stable installed path and signing identity. This is trusted internal build infrastructure, like existing CI, not a security boundary for hostile source. Use a separate `CUBE_DATA_DIR`, job spool, temporary roots, and service labels so capture never leases the ordinary worker pool or reaps another tool's processes. Do not install Boss's production app or use a production Boss engine state directory on these hosts.

One slot covers acquisition, build, all states, and cleanup, not just the instant of image capture. The host atomically claims it; concurrent submissions return busy without creating leases. This deliberately favors predictable GUI ownership over throughput. NativeLink's existing action slots are separate and remain unchanged; build load and available disk are readiness inputs.

### Worker command

The proposed public command is `boss capture`. It submits a job and waits synchronously by default, while all engine and fleet handlers remain asynchronous. Supporting forms are `boss capture status <request>`, `boss capture wait <request> --out-dir <directory>`, and `boss capture cancel <request>`. There is no worker-facing fleet endpoint or credential flag.

```sh
# Use the current workspace's pushed branch and a standard Boss fixture.
boss capture --profile boss --state board --appearance dark --size 1600x900

# Capture the actual unpublished working copy before pushing a UI change.
boss capture --profile boss --state board --source workspace --out-dir .boss-captures/after

# Capture a pinned before revision, using a manifest for multiple states.
boss capture --repo spinyfin/mono --commit <full-sha> --plan capture-plan.json --out-dir .boss-captures/before

# A manifest for another app, with named states selected from that plan.
boss capture --repo <configured-repository> --branch <pushed-branch> --plan capture-plan.json --state empty --state error
```

| Argument/default                                         | Contract                                                                                                                                                                                                                                                                                                                                    |
| -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--repo`                                                 | Defaults to the repository registered for the authenticated worker's current Cube workspace. Engine verifies the remote against that repository; it is not an arbitrary fetch URL. An override must be in the engine and fleet repository allowlists.                                                                                       |
| `--branch` or `--commit`                                 | Mutually exclusive. Default is the worker's bound pushed PR branch, or its sole pushed tracked bookmark. No pushed branch or ambiguous bookmarks yields a source error explaining `--commit` or `--source workspace`; do not guess `main`. Branches resolve once to a full commit SHA before admission and all retry attempts use that SHA. |
| `--source remote`                                        | Default. Build the resolved remote tree. If local changes differ, print the resolved SHA and fail with `LOCAL_CHANGES_NOT_INCLUDED`, recommending `--source workspace`; explicit `--branch`/`--commit` intentionally chooses that revision for before captures and does not apply local changes.                                            |
| `--source workspace`                                     | Snapshot the current jj working-copy tree, including unpublished commits and tracked additions/deletions, against a fetchable base. Default base is the pushed branch if present, otherwise a verified fetched default-branch ancestor. Print both base SHA and tree/overlay digest. Never push automatically.                              |
| `--profile boss`                                         | Expands to the existing Boss Bazel target and isolated capture fixture recipe. `--state`, `--appearance`, `--size`, and repeated `--arg <literal>` express app flags. Unknown states/arguments fail before submission or with the app's validation error; never capture a different state silently.                                         |
| `--plan <JSON file>`                                     | Versioned manifest for builds, fixture/driver commands, states and output names. Mutually exclusive with `--profile`. Paths are resolved inside the workspace or the job's named directories, not the caller's host.                                                                                                                        |
| `--state <name>`                                         | Repeatable filter; absent means all plan states. Each state maps to an expected image name and readiness/drive recipe. Duplicate or unknown names fail.                                                                                                                                                                                     |
| `--out-dir`                                              | Defaults to `<workspace>/.boss-captures/<request-id>/`. CLI creates it with restrictive permissions; path must remain within that workspace, with no symlink escape. Existing unrelated files are never overwritten. Guidance adds this output location to workspace-local ignores.                                                         |
| `--build-timeout`, `--capture-timeout`, `--wait-timeout` | Positive durations, clamped to published host policy; print the effective values. Build deadline is distinct from per-state capture deadline and client wait deadline. Calibration is specified below.                                                                                                                                      |
| `--json`                                                 | Final machine-readable manifest on stdout, progress on stderr. Ordinary mode prints phase, elapsed time and resulting absolute file paths. Logs remain available on failure.                                                                                                                                                                |

Progress reports `resolving`, `uploading`, `waiting for host`, `building`, `capturing <state>`, `cleaning`, and `downloading`, plus a request identifier usable after reconnection. It is driven by phase changes and bounded heartbeat updates, not an unbounded build-log stream through the main engine event loop. Ctrl-C requests cancellation, waits for bounded acknowledgement, and prints whether cleanup is complete or pending; a lost CLI does not remove the host's deadline.

Images land as `<state>.png`, with `manifest.json` and bounded phase logs beside them. Downloads use partial files, verify size/digest/image dimensions, then atomically rename. A result manifest records requested and resolved source, overlay digest, selected states, toolchain and render profile, service version, timings, image hashes and cleanup status. Worker responses use an opaque host handle; detailed fleet identity stays in engine/operator logs under the existing worker sanitization policy. `boss attach <image> --caption ...` remains a separate deliberate evidence action.

| Exit  | Meaning and worker action                                                                                                                                       |
| ----- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `0`   | All requested images verified, downloaded and cleanup verified.                                                                                                 |
| `2`   | Invalid options/plan/source selection; correct the named field.                                                                                                 |
| `3`   | Source unavailable or snapshot conflict/mismatch; fetch the specified source or use a valid workspace snapshot. No app launched.                                |
| `4`   | Build failed; inspect `build.log`, fix the build, then resubmit.                                                                                                |
| `5`   | Launch, driver, readiness, timeout or image failure; inspect the named state and phase log. Partial images are explicitly marked incomplete.                    |
| `6`   | Remote unavailable, disabled, or capacity wait expired; print `No local app was launched` and whether explicit fallback is eligible.                            |
| `7`   | Authentication/authorization/configuration failure; report the diagnostic to the operator. This is not fallback eligibility.                                    |
| `8`   | Cleanup incomplete, result transfer failed, or acceptance outcome uncertain; use `status`/`wait` with the same request. Never resubmit on another host blindly. |
| `130` | User cancellation; report whether cleanup was acknowledged or remains pending.                                                                                  |

Local fallback is `boss capture ... --local --after-unavailable <request-id>`. The engine verifies a matching source/plan and a current remote-unavailable result, and prints a prominent warning that local windows and verification dialogs may appear. It authorizes the CLI to invoke the same isolated runner from a verified, version-pinned release locally; fleet secrets are never returned. If that runner is not installed, report the required installation instead of building or launching an untracked substitute. Busy capacity, a build/capture error, permission denial, expired credentials, or an uncertain remote acceptance do not qualify. If the engine itself is unreachable, this worker command fails; the repo owner can deliberately use the documented manual isolated capture recipe. There is no automatic local retry, including when the kill switch is off.

### Source and capture plan

Source is a canonical repository identifier plus exactly one branch or full commit, resolved to an immutable SHA. Repo URLs and fetch credentials come from service configuration. Authenticate source access using read-only repository credentials provisioned for the capture account; never forward a worker's SSH agent or GitHub token. Reject untrusted fork repositories. A missing branch/commit fails before build.

Workspace mode sends a content manifest of changed regular files (bytes, executable bit, digest), safe relative symlinks, and deletions relative to the base tree. Derive it from one frozen jj tree, not repeated filesystem reads while the worker edits. Include binary files and renames as delete/add; exclude untracked/ignored files and `.git`, `.jj`, service state and capture outputs. Reject conflicts, submodule changes, unsupported entry types, absolute/traversing paths and symlink escapes rather than producing an approximation. The engine checks the snapshot against the authenticated workspace, streams it to the selected host, and the host applies it to a freshly positioned Cube workspace and verifies the resulting canonical tree manifest. A caller-supplied hash is not proof of the received bytes. Before/after manifests expose the source difference for review.

The versioned plan has `build` (Bazel targets, artifact kind/path mapping and an allowlisted argument vector), optional fixture startup commands, and named `states`. Each state has app argv/environment, readiness, a driver, expected PNG name and timeout. Commands are executable-plus-argv with a workspace-relative working directory; there is no implicit shell interpolation. A repository script may explicitly be the driver, because repo code is already trusted to build. Service-owned substitutions are structured references to `workspace`, `artifacts`, `scratch`, `output` and fixture sockets, not arbitrary host paths. Secret-bearing and service-control environment variables cannot be supplied by the plan.

Two capture modes are part of v1:

1. **App-produced output:** Boss's `--capture-to`/`--capture-…` flags or another app's snapshot driver writes the declared PNG. The service validates completion, image type, dimensions and expected file names. Boss uses a job-private socket, `BOSS_ENGINE_AUTOSTART=0`, and no inherited `BOSS_EVENTS_SOCKET`; fixtures that need an engine launch an explicitly isolated one under the job root.
2. **Window capture after a repository driver:** A bounded driver uses the app's test API or Accessibility automation to reach a state, then signals readiness through the job control pipe. The installed signed helper uses ScreenCaptureKit to capture the window belonging to the tracked app process, selected by an explicit window identifier/title rule. Ambiguous or missing windows fail; it never captures the whole desktop as a substitute. A script can use explicit AppleScript where granted, but the service does not invent a scripting language or silently grant Automation access.

Sequential states can share a launched app when the plan says so; otherwise launch a fresh instance. Cleanup covers every fixture and driver as well as the target app. An image file appearing is not sufficient readiness or successful exit.

### gRPC contract

Use a new `capture.v1` protobuf package, generated with the existing Bazel prost/tonic toolchain. Version the manifest separately, add fields compatibly, never reuse field numbers, and negotiate supported plan modes and limits in health. Do not add screenshot messages to `boss.spoke.v1`.

| RPC                    | Semantics                                                                                                                                                                                                                                                                    |
| ---------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Health`               | Authenticated readiness, service version, capabilities, render profile, slot occupancy, draining/quarantine reason, and effective limits. Cheap checks do not launch apps. Deployment's separate canary performs a real capture.                                             |
| `UploadSource(stream)` | Optional bounded manifest/file chunks; engine principal and content digest own a short-lived upload. Verify content before acknowledging a source handle. Expire abandoned uploads.                                                                                          |
| `SubmitJob`            | Request UUID, canonical request hash, pinned source, optional upload handle, plan and phase/absolute deadlines. Atomically persist acceptance and reserve the single slot before returning host job ID. Busy is `RESOURCE_EXHAUSTED` with retry delay; no hidden host queue. |
| `GetJob` / `WatchJob`  | State, monotonically increasing event cursor, bounded log chunks and final manifest. Reconnect from cursor; if retention removed earlier logs, report the gap.                                                                                                               |
| `ReadArtifact`         | Stream a named manifest artifact from an offset with total size and digest; never accept a filesystem path. Also returns logs for failed captures.                                                                                                                           |
| `CancelJob`            | Idempotent transition to cleanup, not a claim that cancellation already killed everything.                                                                                                                                                                                   |

Accepted states progress through `accepted -> preparing -> building -> capturing -> cleaning -> succeeded/failed/cancelled`. A crash or cleanup failure leaves `recovering`/`quarantined`, never `succeeded`. Persist the original failure alongside cleanup failure. Separate transport codes from job outcomes: malformed/forbidden requests are rejected; compilation and UI failures are durable job results even if the gRPC call succeeded.

Idempotency is keyed by authenticated engine identity plus UUID and request hash. Repeated identical submissions return the original job; changed content with the same UUID is rejected. Persist the acceptance record before effects, reconcile an uncertain reply with that same host, and keep tombstones through the advertised retry window after artifacts expire. Expired request tokens cannot trigger execution again. A disconnected stream does not cancel a durable job; explicit cancellation, lease expiry or the absolute job deadline does. gRPC [deadlines](https://grpc.io/docs/guides/deadlines/) bound RPCs, while [cancellation](https://grpc.io/docs/guides/cancellation/) requires application cooperation; neither replaces a process watchdog.

Measure cold/warm builds, state times, normal source/image sizes, recovery and concurrent worker bursts during the feasibility and acceptance entries. Initial calibration candidates are a two-hour build ceiling, two-minute per-state capture ceiling and one-minute cleanup grace, with a separate total deadline covering preparation and all selected states. These are proposed measurement inputs, not asserted safe production defaults. Record the observed peak and chosen margin in the implementing PR; advertise effective finite limits for upload bytes, images, logs, spool use, queue wait and phase deadlines. Callers reject oversized plans or retry busy admission within their wait deadline; nothing silently truncates an image or turns a limit into successful capture.

### GUI session and permissions

The installer creates `com.brianduff.capture-service` and `com.brianduff.capture-watchdog` user LaunchAgents with stable Developer ID signatures, executable paths and a GUI session requirement. A LaunchDaemon or SSH login alone is not proof of an Aqua session. Readiness requires the expected console user, unlocked usable GUI session and selected display profile; logout, lock, sleep, missing display or wrong user withdraws the host. Boot recovery must wait for that GUI session; do not disable FileVault or assume unattended login is configured.

Record a per-host render profile: macOS/Xcode versions, display pixel dimensions and scale, color profile, locale, time zone, appearance and fonts. For hardware needing a display, provision a supported display or physical display emulator and prove its behavior after reboot. Do not assume an undocumented virtual-display API is available. Pin before/after requests to compatible profiles, preferentially the same host, and reject an incompatible replacement unless the caller explicitly starts a newly labeled comparison.

The in-process Boss path needs no Screen Recording according to its implementation. Generic window capture does: Apple's [ScreenCaptureKit sample](https://developer.apple.com/documentation/screencapturekit/capturing-screen-content-in-macos) requires the user's Screen Recording grant. Accessibility is needed only for a driver that uses it; Apple Events Automation is a separate grant where applicable. Provision grants for the actual signed helper/service identity in its launchd execution context, verify them by exercising that exact identity, and never automate clicking consent dialogs. A permission change or signature mismatch makes the affected capability unavailable with the precise remediation. Developer Tools and Local Network grants must likewise be verified in the real context, following the NativeLink precedent rather than assuming its grants transfer.

### Authentication and trust

Use mutual TLS on the private fleet network. Each host has a distinct certificate matching its configured DNS identity; engines have client certificates with a capture-client role. Validate chain, expiry, server name and allowed client identity, not just private-network reachability. [gRPC authentication](https://grpc.io/docs/guides/auth/) supports mutual certificate authentication; use the existing tonic TLS dependencies. Do not use spoke enrollment or expose a public unauthenticated health endpoint.

Provision capture-specific trust material through the existing protected deployment secret channel, with owner-only files outside leased workspaces and artifact archives. Keep the CA signing key out of the service and engine. Rotate leaf certificates with overlap and atomic replacement; reload trust without dropping cleanup work. Alert before expiry, reject revoked identities through a reloadable allowed-identity policy, and recheck authorization on every RPC. Deployment updates the engine's endpoint manifest and trust bundle from the same validated host inventory. Installation includes the operational rotation procedure, not a new online certificate authority.

Workers authenticate using the existing Boss worker connection. The engine derives the worker/workspace identity, verifies plan/source/output confinement and job ownership for every operation, then connects to the fleet using its own credentials. The client library never returns these credentials to `boss`. Build/driver processes get an allowlisted environment, no inherited worker tokens, signing keys, deployment credentials, fleet TLS paths or production Boss sockets. Keep the TLS identity in the supervisor process and protect its files from the job runner using the host execution profile. This reduces accidental exposure; shared-user trusted CI execution is not a promise to contain deliberately hostile code. If untrusted repositories become required, this trust decision must change before enabling them.

### Build, lifecycle and recovery

Use Cube JSON commands, not direct registry/database writes. Before lease acquisition, fsync a job ownership record; use a unique ownership string with `cube workspace lease <repo> --task <owner> --release-on-setup-failure --json`. After a lost reply or crash, find exactly that owner through Cube's listing and recover its lease; never acquire another lease blindly. Heartbeat only while a live supervisor owns the job. Position with `cube workspace goto --workspace <path> --revision <sha>`, verify the checked-out source, then apply the verified overlay if present. Service-owned pools prevent capture cleanup from affecting ordinary workers.

Run builds through Bazel with repository/host cache configuration intact, using `--remote_download_outputs=toplevel` only to materialize launch artifacts. Reuse compatible pool workspaces and output bases. No `bazel clean`, cache-busting flags, local fallback for a failed remote executor, or direct Cargo builds. Resolve declared outputs using Bazel metadata, not guessed `bazel-bin` names. For Boss, unpack the built bundle into a recorded job-owned staging directory, validate it, and launch its executable directly under supervision. Preserve resource layout and signing; do not change the bundle ID. Generic Bazel executable targets launch their declared output with required runfiles. If a target needs launcher behavior, its adapter must explicitly inventory every resulting bundle under the job's private `TMPDIR`.

Persist lease ID, canonical workspace/output roots, process identities `(pid, start time)`, launchd job labels, staged bundle paths, deadlines and cleanup progress before their associated effects. A separate watchdog process observes supervisor heartbeat and absolute deadlines; it must still act when the service runtime is wedged. launchd restarts both agents. Startup reconciliation and watchdog cleanup use the same idempotent routine, protected by a per-job ownership lock. A crash during launch is reconciled using the job's label, private directories and process ancestry; recording only the returned PID leaves an unsafe crash window.

Cleanup is ordered:

1. Stop admission and drive the job into `cleaning`. Stop driver/fixture work; TERM tracked app identities, then KILL after grace. Use `workspace_procs` for descendants/reparented workspace processes, plus recorded bundle/executable and launchd identities for apps whose working directory moved. Never use `pkill Boss` or global name matches. Detect PID reuse and report unknown ownership rather than killing a replacement process.
2. Verify all owned launch/driver/fixture processes have stopped. Unregister **each recorded bundle path** from LaunchServices, including launcher-created copies, then remove job-owned bundles and temporary state. The feasibility entry must validate the macOS `lsregister` path-specific unregister/inspection behavior on the supported OS; never reset the global LaunchServices database or unregister by bundle ID, which is shared with other builds. A failed verification preserves the ownership record and quarantines the host.
3. Remove overlay/fixture/output scratch from the workspace after copying bounded result artifacts to the service spool. Release the exact Cube lease. Inspect the returned process report and then verify both lease absence and no surviving owned processes/registrations/directories; successful release alone is insufficient. Preserve reusable workspaces, Bazel servers/caches and Cube's shared source store as explicitly retained infrastructure, not per-job litter.
4. Mark cleanup complete and release the host slot. Results become successful only after this boundary. Retain bounded logs/images/manifests for resumable download, then delete them by the advertised retention policy. This intentional artifact retention is distinct from leaked runtime state; storage exhaustion fails admission before launching another job.

A timeout is enforced in the service supervisor/watchdog, not by wrapping `bazel` in shell `timeout`. A capture hang cannot keep its lease alive indefinitely. During power loss no software can clean; on reboot the host stays unavailable until reconciliation completes. An unreapable process, inaccessible registry, failed unregister, or disk failure is a host quarantine with operator-visible evidence, not an infinite cleanup loop or successful result. Repeated cleanup attempts are bounded and retain enough ownership state for repair.

### Router, health and kill switch

The engine reads the generated capture endpoint inventory. Lazily probe hosts while requests are pending, with jitter, deadlines and backoff; avoid a new permanent idle polling loop. Filter by readiness, API capabilities, source authorization and render profile, then choose least busy, rotating ties. With one slot, this is round-robin among idle compatible hosts. Host-side atomic admission settles races between engines; retry a busy rejection on another compatible host within the caller's queue deadline.

Write the chosen host/request mapping durably before submit, so engine restart can reconcile acceptance and resume downloads. Keep this small journal owned by the client/router rather than adding screenshot columns to Boss's work DB. Retry before acceptance only when absence of acceptance is proven. After a lost submit reply, query the same host and idempotency key; if unreachable, return `OUTCOME_UNKNOWN` and the request ID. Never run the same accepted job on a second host. A new attempt is allowed only after the first is terminal or its hard deadline and verified recovery establish it is no longer running.

Add `remote_screenshot_capture`, default **ON**, in engine feature flags. Off disables new remote admissions and health activity while preserving status, cancellation and cleanup for existing jobs. It returns an explicit disabled result; it never triggers local launch. The previous manual isolated capture remains available only deliberately. There is no dependency on spoke availability, registry, slot allocation or review flow.

### Deployment and updates

Publish a signed `darwin-arm64` service/runner/helper bundle with `tools/release` via a new capture product manifest and Buildkite release pipeline. Pin Cube, jj, Bazel and helper versions in the release's prerequisites/manifest; install or verify them using the existing repobin/release tooling, not PATH guesses. Reuse existing signing/verifying scripts; retain one verified rollback version. No signing material is copied to capture hosts.

Read Darwin entries from NativeLink's `hosts.json` through its existing inventory validation. A separate capture configuration supplies port, repository allowlist, render requirements and capacity/retention policy; every configured host must come from that inventory. Reuse the existing restricted SSH deployment channel, pinned host keys, versioned staging, manifest checks and pending-transaction/rollback logic. Generalize only the narrow service installation seam needed by a second consumer; retain NativeLink's drain, scheduler and health adapters unchanged. Capture has its own labels, installation root and transaction state and never drains NativeLink just to replace the screenshot service.

Roll out a canary host, then the remaining Macs one at a time: stage and verify, mark draining, wait for its accepted capture/cleanup, stop the capture agents, atomically install, restart, reconcile and exercise a real smoke capture. On failure restore the previous verified release, test it, stop the rollout and leave the failed host unavailable if recovery fails. The full inventory is the target; a missing GUI session/grant is a named installation prerequisite, not a silently omitted Mac. Adding/removing a Mac updates the one inventory, generated endpoints and deployment set together.

**Deployment disclosure:** the design alone changes no behavior. Release/deployment PRs ship installed-host changes inert until the repo owner approves the existing style of Buildkite rollout block and completes any one-time GUI/privacy setup. The default-on engine flag makes remote capture usable once endpoints and credentials are installed; worker guidance switches only after end-to-end fleet acceptance. No additional approval is introduced for routine individual screenshots.

### Observability and acceptance

Emit structured events using the existing tracing stack: request/attempt correlation, resolved SHA/overlay digest, host, phase, duration, effective limits, image sizes/digests, cancellation reason and cleanup outcomes. Keep environment values, credentials and raw source out of logs. Expose bounded metrics for ready/busy/quarantined hosts, queue delay, build/capture/cleanup durations, outcome categories, spool bytes, recovery attempts and orphan counts through the fleet's existing Prometheus/textfile collection. Alert on quarantine, no eligible hosts, credential expiry, or sustained failures; do not add a new dashboard product.

Behavioral tests run through Bazel: schema compatibility and real loopback mTLS; duplicate submission and lost replies; bounded uploads with path traversal/symlink/PID-reuse cases; process hangs/crashes and Cube setup failure; restart at each ownership transition; output verification and interrupted downloads; routing busy/dead/profile-mismatched hosts; and worker authorization with no fleet-secret exposure. Reuse process fixtures and fake command transports where appropriate for unit tests. They are not evidence that a real Mac's GUI, TCC or LaunchServices path works.

The acceptance campaign uses the genuine `boss capture -> isolated engine -> mTLS service -> real Cube -> cached Bazel -> real Boss capture -> cleanup -> worker download -> boss attach` path on fleet Macs. It also drives a small real GUI fixture through the generic driver/helper path. Record cold/warm behavior without cache busting, before/after source provenance, every requested state, permission denial, dead-host routing, concurrent workers, app hang, service/watchdog restart, engine restart, cancelled transfer, and reboot recovery. Verify zero remaining job leases/processes/bundles/registrations after each destructive case, then run another successful request on that host. Preserve an unrelated app instance to prove cleanup did not kill by bundle name. Repeat success/hang/recovery cycles at least ten times per tested configuration and run a smoke capture on every inventory Mac; record counts and actual results. Some cases need host actions that a worker cannot perform: approving each gated run, rebooting a host, and changing a privacy grant for the denial case. These are owner-run prerequisites, requested case by case and named in the report. A case the owner declines is recorded as not run, never as passed.

GUI tests run via `bazel test` on the approved fleet GUI profile, retaining the existing hermetic wrapper and isolated HOME/state. A fixture cannot waive sandbox restrictions or access production Boss state. If genuine end-to-end execution needs host access that an ordinary sandboxed test cannot have, use the installed service's bounded operational canary through the normal CLI in the gated fleet acceptance job; do not run a test binary unsandboxed. The acceptance report distinguishes those operational measurements from Bazel test results. This gate blocks the subsequent guidance/default migration; earlier service PRs must already have their own meaningful tests and disclosure.

## Risks / open questions

- **GUI feasibility is unproven across the inventory.** The first investigation must record actual login/display/lock/reboot behavior and exact permissions per host. Unsupported hosts are installation work to resolve before fleet acceptance. A need for fundamentally different isolation/session architecture requires a design revision before dependent implementation.
- **LaunchServices cleanup uses an OS-specific tool.** Validate path-based unregister and readback, including duplicate bundle identifiers and launcher extraction. If absence cannot be verified, do not weaken the invariant to “the command exited zero”; revise the materialization/registration strategy before shipping.
- **General drivers can escape simple process groups.** Reuse identity-aware process tracking and explicitly test reparenting, helper launch and changed working directory. Trusted CI jobs that deliberately install unrelated services are outside the plan contract and must be rejected during review/configuration.
- **Shared CI accounts have privileges.** No untrusted source is accepted. The host profile protects accidental access to service secrets and unrelated state but is not a hostile-code isolation guarantee. Fleet owner provisioning must confirm this trust model before enabling repositories.
- **Budgets need measured margins.** Build durations, disk use and GUI readiness vary. Implementing PRs must publish peaks and margins; acceptance must show cold startup and normal concurrent requests do not hit the selected bounds. A cap failure must name its phase and action, never invite cache bypass.
- **Worker source semantics must remain visible.** A pushed SHA and an unpublished overlay can match file content but do not have the same remote provenance. Manifest, progress and evidence captions must distinguish them. Unsupported tree entries fail; they are not dropped.
- **Signing identity survives updates only if maintained.** Exercise the actual installed candidate after replacement and rollback; previous NativeLink success is insufficient evidence for the new identity.

These are validation and implementation responsibilities under the chosen design, not unanswered option forks. No owner-question manifest is proposed. Keep dated fleet measurements and rollout status in the separate feasibility/acceptance reports below; amend this design's durable reasoning explicitly if a premise changes.

## Proposed implementation task breakdown

Breakdown size: 12 entries (12 in-scope, 0 deferred) — Twelve entries, one per reviewable capability: a gated fleet probe, the feasibility investigation that runs it, service transport, owned execution and cleanup, generic window capture, durable jobs, fleet deployment, routing, the engine request family, the worker CLI, real fleet acceptance, and the guidance migration. Workers cannot reach the fleet Macs, so every fleet-facing entry (probe, feasibility, release, acceptance) runs through a Buildkite job the repo owner approves. Each of those entries names its owner-run host actions (approvals, reboots, privacy grants) explicitly. The engine request family and the CLI are split at the protocol-and-handler versus consumer seam, sized against the current shared request contract with BOSS_COORDINATOR.md's per-verb costs as a conservative reference. Every entry stays at or under 25 files and 1,500 changed lines including tests and build plumbing; the engine request entry is the largest at 23 files. Paths under tools/capture-service/ and tools/boss/capture-client/ are proposed; other paths exist today. New crates include their manifests and Cargo.lock updates, with MODULE.bazel.lock changed only if dependency facts change. No entry relies on a check bypass. The feasibility investigation gates all implementation because a failed premise requires a design amendment first. After the runner lands, window capture and durable jobs run in parallel. After durable jobs, fleet release runs in parallel with the router, engine and CLI chain. Fleet release also waits for any other open NativeLink release change, because the repo owner allows one at a time. Acceptance joins deployment and the CLI, and guidance follows acceptance. Confidence is medium because the feasibility study may change host-session or cleanup assumptions that later entries build on.

### Add the gated fleet capture feasibility probe

Add a repository-landed probe that lets a worker gather the fleet facts the remote-screenshot design depends on (tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md). Workers cannot reach the fleet Macs directly, so the probe runs from CI. Write tools/capture-service/feasibility/probe.py, a read-only host script that prints one JSON report covering the console user and whether an Aqua session is active (`launchctl print gui/<uid>`), screen lock and sleep settings (`pmset -g`), attached displays with pixel size, scale and color profile, macOS/Xcode/Bazel/Cube/jj versions, locale, time zone and appearance. Using a Boss.app bundle staged in a probe-owned temporary directory, it runs one isolated capture (`--capture-to`, a probe-private `BOSS_SOCKET_PATH`, `BOSS_ENGINE_AUTOSTART=0`, no inherited `BOSS_EVENTS_SOCKET`) launched into the user's GUI domain. It records timing, PNG size and dimensions. It then unregisters that exact bundle path with `lsregister -u`, reads the LaunchServices database back to confirm the path is absent, and deletes the bundle, never resetting the global database or unregistering by bundle id. Write tools/capture-service/feasibility/run_probe.py, the hub-side driver. It reads the darwin-arm64 entries of tools/remote-execution/nativelink/release/hosts.json from the checkout, copies the probe and bundle to each host, runs it over ssh with the same BatchMode, StrictHostKeyChecking and pinned known_hosts options the NativeLink controller uses, and writes per-host JSON plus a summary as Buildkite artifacts. Do not edit or import files under tools/remote-execution/nativelink/; the repo owner allows one NativeLink change at a time. Add .buildkite/pipeline-capture-feasibility.yml, uploaded from .buildkite/pipeline.yml only for a main build with `CAPTURE_FEASIBILITY=1`. It builds the Boss bundle on the `macos-arm64` queue, waits at a `block` step for the repo owner's approval, then runs the driver on the `nativelink-grafana` queue with the existing `NATIVELINK_DEPLOY_SSH_KEY` and `NATIVELINK_DEPLOY_KNOWN_HOSTS` secrets and `concurrency_group: mono-nativelink-workers`, so it never overlaps a NativeLink rollout. Exclude `CAPTURE_FEASIBILITY=1` builds from `boss-release-decide` and update its trigger test. The probe must not reboot, lock or sleep a host, change privacy grants, or stop NativeLink. State in the PR body that it ships inert until the repo owner starts and approves a run, and that it reuses the NativeLink deploy secrets. Document in tools/capture-service/feasibility/README.md how to start a run (`bk build create -p mono -b main -e CAPTURE_FEASIBILITY=1`) and read the artifacts. Test the driver, report schema and pipeline conditions with a fake transport through `bazel test`.

Task kind: project_task

Major deliverables:

1. Read-only host probe and hub-side driver that reach every darwin-arm64 host in tools/remote-execution/nativelink/release/hosts.json over the existing pinned deployment SSH channel and return a per-host JSON report: console user, GUI session and display state, OS/Xcode/tool versions, render profile, an isolated Boss `--capture-to` capture with timings and sizes, and a path-specific LaunchServices register/unregister/readback check on a probe-owned bundle.
2. Manually started Buildkite pipeline on main, gated by a block step the repo owner approves before each run and serialized with NativeLink rollouts, plus tests of the driver, report parsing and trigger conditions with a fake transport.
   Likely changed files:

- `tools/capture-service/feasibility/probe.py` (new)
- `tools/capture-service/feasibility/run_probe.py` (new)
- `tools/capture-service/feasibility/probe_test.py` (new)
- `tools/capture-service/feasibility/BUILD.bazel` (new)
- `tools/capture-service/feasibility/README.md` (new)
- `.buildkite/pipeline-capture-feasibility.yml` (new)
- `.buildkite/steps/capture-feasibility.sh` (new)
- `.buildkite/pipeline.yml`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`
  Estimated size: ~9 files / ~650 changed lines

Reasoning: Workers run in cube workspaces on the owner's laptop and cannot reach the fleet Macs, so feasibility needs a route that lands in the repo. The existing NativeLink deploy step already reaches every inventory Mac from headcrash over pinned SSH as the CI login user. Medium because the probe is read-only, and its only host effect is a probe-owned temporary bundle it registers and removes. It must not edit NativeLink files, so it calls ssh with the same options instead of importing the controller. Nine files.
Scope: in-scope
Effort: medium
Dependencies: none

### Validate fleet GUI and cleanup prerequisites

Use the gated feasibility probe in tools/capture-service/feasibility/ to validate the premises of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md on every darwin-arm64 host in tools/remote-execution/nativelink/release/hosts.json. Start a run on main with `bk build create -p mono -b main -e CAPTURE_FEASIBILITY=1`. If the worker's Buildkite token cannot create builds, ask the repo owner to start it. The repo owner approves the pipeline's block step for every run. Read the per-host JSON artifacts. The following are owner-run prerequisites the worker cannot perform: approving each run; rebooting a host to check that the GUI session, display and automatic login return; locking or sleeping a host; installing a display emulator; and granting or inspecting a privacy permission for a signed identity. Request each one through a blocked question that names the host and the action, then rerun the probe after the owner reports it done. Record any premise the owner declines to test as unverified, not passed, and do not claim that an Apple utility's grant proves permissions for the future signed helper. Write the dated results to tools/boss/docs/investigations/remote-screenshot-fleet-feasibility.md: a per-host matrix, cold/warm build time, per-state capture time, image and log sizes, the exact lsregister unregister and readback procedure, and an explicit pass/fail per premise. If a premise fails, amend the design doc's reasoning in the same PR before any implementation entry starts.

Task kind: investigation

Major deliverables:

1. Dated per-host feasibility report built from approved probe runs on every inventory Mac, covering GUI session, display and render profile, tool versions, real Boss capture timing and sizes, and the verified LaunchServices unregister/readback procedure.
2. Explicit pass/fail per design premise. Premises that need an owner-run host action (reboot, lock/sleep, privacy grant, display emulator) are recorded as verified only after the owner performed it, and as unverified otherwise. Any failed premise comes with the required design amendment.
   Likely changed files:

- `tools/boss/docs/investigations/remote-screenshot-fleet-feasibility.md` (new)
- `tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md`
  Estimated size: ~2 files / ~300 changed lines

Reasoning: Only two documents change. The work is interpreting probe output across eight hosts and coordinating the owner-run host steps a worker cannot do itself. Medium because it validates a chosen architecture rather than comparing alternatives. It gates every implementation entry because a failed premise requires a design amendment first.
Scope: in-scope
Effort: medium
Dependencies: Add the gated fleet capture feasibility probe

### Establish the independent capture API and authenticated service

Create the capture service's protocol crate and minimal service, following the gRPC contract, authentication and boundaries sections of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. Add a new `capture.v1` protobuf package under tools/capture-service/protocol/ generated with the same Bazel prost/tonic rules used by tools/boss/protocol-spoke, plus versioned capture-plan types and validation (executable-plus-argv commands, workspace-relative paths, structured substitutions, rejection of secret-bearing environment variables). Add tools/capture-service/ with a service binary and an operator diagnostic subcommand: mutual TLS with per-host server certificates and an allowed client-identity policy, an authenticated Health RPC reporting version, capabilities, slot state and effective limits, and the job RPCs (UploadSource, SubmitJob, GetJob/WatchJob, ReadArtifact, CancelJob) returning an explicit unavailable status until the durable runner is connected. Do not import boss.spoke.v1 types or Boss engine crates. Test real loopback mTLS (valid, expired, wrong-name and unauthorized clients) and protobuf/plan compatibility through `bazel test`. Use minimal Bazel visibility. Add the crates to the root Cargo workspace and keep Cargo.lock in step using the hermetic Cargo wrapper.

Task kind: project_task

Major deliverables:

1. `capture.v1` protobuf contract, versioned capture-plan types with validation, and generated tonic/prost bindings built with the existing Bazel toolchain and minimal visibility.
2. Capture service binary and operator diagnostic command with mutual TLS identity validation, an authenticated Health RPC with capability negotiation, and job RPCs that return an explicit unavailable status, proven with real loopback mTLS and schema compatibility tests.
   Likely changed files:

- `tools/capture-service/Cargo.toml` (new)
- `tools/capture-service/BUILD.bazel` (new)
- `tools/capture-service/protocol/Cargo.toml` (new)
- `tools/capture-service/protocol/BUILD.bazel` (new)
- `tools/capture-service/protocol/proto/capture/v1/capture.proto` (new)
- `tools/capture-service/protocol/src/lib.rs` (new)
- `tools/capture-service/protocol/src/plan.rs` (new)
- `tools/capture-service/src/lib.rs` (new)
- `tools/capture-service/src/main.rs` (new)
- `tools/capture-service/src/tls.rs` (new)
- `tools/capture-service/tests/transport.rs` (new)
- `tools/capture-service/protocol/tests/compat.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)
  Estimated size: ~15 files / ~1050 changed lines

Reasoning: One exercised transport boundary: the protocol crate and its minimal service consumer land together so the contract is tested end to end. The patterns already exist in the repo (tonic/prost codegen in tools/boss/protocol-spoke, tonic TLS dependencies), so this is medium. The care points are mTLS identity checks and plan path-confinement validation. Fifteen files, mostly new, well under the 25-file target.
Scope: in-scope
Effort: medium
Dependencies: Validate fleet GUI and cleanup prerequisites

### Implement the owned Cube capture runner and watchdog

Build the host lifecycle crate at tools/capture-service/runner/ described in the 'Build, lifecycle and recovery' section of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. Before each effect, fsync a job ownership record (lease id, workspace and output roots, process identities as pid plus start time, launchd labels, staged bundle paths, deadlines, cleanup progress). Acquire a lease from a service-owned Cube pool (separate CUBE_DATA_DIR) using `cube workspace lease <repo> --task <owner> --release-on-setup-failure --json`, recover an existing lease for the same owner after a crash, position with `cube workspace goto --revision <sha>`, build with Bazel using the repo's cache configuration and `--remote_download_outputs=toplevel` only for launch artifacts, stage the built Boss bundle in a job-owned directory and launch it under supervision with the isolated capture profile (job-private socket, `BOSS_ENGINE_AUTOSTART=0`, no inherited BOSS_EVENTS_SOCKET). Implement the ordered cleanup: TERM then KILL tracked identities using lib/rust/workspace_procs, never global name matches; unregister each recorded bundle path with the lsregister procedure validated by the fleet feasibility investigation; remove job state; release the exact lease and verify lease absence and no survivors; quarantine on any unverified step. Add an independent watchdog process that enforces absolute deadlines when the supervisor is wedged, sharing one idempotent cleanup routine under a per-job lock. Provide a run-once diagnostic entry point. Test crashes at each ownership transition, hangs, reparented processes, PID reuse and Cube setup failure through `bazel test`. Widen visibility of lib/rust/workspace_procs and lib/rust/process_runner only to the new crate.

Task kind: project_task

Major deliverables:

1. Reusable runner crate with durable ownership records, Cube lease acquisition and crash reconciliation in a service-owned pool, pinned-source positioning, cached Bazel build and tracked launch of the built artifact, including the isolated Boss app-produced capture profile.
2. Independent watchdog, identity-fenced termination, per-path LaunchServices unregister, lease and survivor verification, and host quarantine, with crash/hang/restart lifecycle tests and an operational run-once real-capture check.
   Likely changed files:

- `tools/capture-service/runner/Cargo.toml` (new)
- `tools/capture-service/runner/BUILD.bazel` (new)
- `tools/capture-service/runner/src/lib.rs` (new)
- `tools/capture-service/runner/src/main.rs` (new)
- `tools/capture-service/runner/src/cube.rs` (new)
- `tools/capture-service/runner/src/build.rs` (new)
- `tools/capture-service/runner/src/ownership.rs` (new)
- `tools/capture-service/runner/src/cleanup.rs` (new)
- `tools/capture-service/runner/tests/lifecycle.rs` (new)
- `tools/capture-service/profiles/boss.json` (new)
- `tools/capture-service/protocol/BUILD.bazel`
- `lib/rust/workspace_procs/BUILD.bazel`
- `lib/rust/process_runner/BUILD.bazel`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)
  Estimated size: ~16 files / ~1400 changed lines

Reasoning: This is the cleanup invariant the whole design rests on. It needs crash-safe ownership records written before each effect, PID-reuse-safe termination, a watchdog that still acts when the supervisor is wedged, and verification that goes beyond Cube's exit code. That correctness reasoning justifies large. A runner without the watchdog and verified cleanup would not be a complete capability, so they stay together at 16 files.
Scope: in-scope
Effort: large
Dependencies: Establish the independent capture API and authenticated service

### Add generic driven window capture

Implement the second v1 capture mode from the 'Source and capture plan' and 'GUI session and permissions' sections of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. Add a small signed Swift helper under tools/capture-service/macos/ that uses ScreenCaptureKit to capture only the window belonging to a tracked app process, selected by an explicit window identifier or title rule; ambiguous or missing windows fail, and it never falls back to whole-desktop capture. Report Screen Recording denial or signature mismatch as a named, actionable capability failure. Add a runner driver adapter (tools/capture-service/runner/src/driver.rs) that runs a bounded repository-owned driver command, waits for its readiness signal on a job control pipe, then invokes the helper and validates the PNG. Never automate consent dialogs. Add a small real GUI fixture app and tests through `bazel test` covering correct state, ambiguity, denial and timeout. Document which grants (Screen Recording, Accessibility, Apple Events) each driver mode needs. Keep Boss's existing app-produced `--capture-to` path as the default for Boss.

Task kind: project_task

Major deliverables:

1. Signed macOS capture helper that selects the tracked app's window by explicit identifier/title rule and writes a PNG through ScreenCaptureKit, with permission and readiness diagnostics and a stable signing identity.
2. Runner driver adapter with a job control pipe for readiness, proven by GUI fixture tests for correct state, ambiguous or missing window, permission denial and timeout, with documentation of the exact grants each driver mode needs.
   Likely changed files:

- `tools/capture-service/macos/BUILD.bazel` (new)
- `tools/capture-service/macos/Sources/CaptureHelper.swift` (new)
- `tools/capture-service/macos/Info.plist` (new)
- `tools/capture-service/macos/CaptureHelper.entitlements` (new)
- `tools/capture-service/macos/Tests/CaptureHelperTests.swift` (new)
- `tools/capture-service/macos/Fixtures/CaptureFixture.swift` (new)
- `tools/capture-service/runner/src/driver.rs` (new)
- `tools/capture-service/runner/src/lib.rs`
- `tools/capture-service/runner/BUILD.bazel`
- `tools/capture-service/runner/tests/driver.rs` (new)
  Estimated size: ~10 files / ~1050 changed lines

Reasoning: The logic is bounded: find one window owned by a tracked pid, capture it and write a PNG, plus a driver readiness pipe. Most of the uncertainty is environmental (TCC grants, signing identity), and the feasibility investigation settles that before this starts, so medium. This is an additive capture mode, so it runs in parallel with the durable-jobs entry once the runner exists. Ten files.
Scope: in-scope
Effort: medium
Dependencies: Implement the owned Cube capture runner and watchdog

### Connect durable capture jobs and artifact transfer

Connect the runner crate to the capture gRPC service, following the gRPC contract and lifecycle sections of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. Implement SubmitJob with one host slot claimed atomically for acquisition, build, all states and cleanup; return RESOURCE_EXHAUSTED with a retry delay when busy, with no hidden queue. Persist the acceptance record keyed by authenticated client identity plus request UUID and canonical request hash before any effect; identical resubmission returns the original job, and changed content under the same UUID is rejected; keep tombstones through the advertised retry window. Implement GetJob/WatchJob with a monotonic event cursor and gap reporting, CancelJob as an idempotent transition to cleaning, and state progression accepted -> preparing -> building -> capturing -> cleaning -> succeeded/failed/cancelled, with recovering/quarantined after a crash or cleanup failure. A job is only successful after the runner verifies cleanup. Implement UploadSource for workspace overlays (changed files with bytes, mode and digest, safe relative symlinks, deletions; reject traversal, symlink escape, submodules and unsupported entries) and verify the applied tree on the host. Implement ReadArtifact streaming by manifest name and offset with size and digest, never by filesystem path. Add bounded spool retention, restart reconciliation of in-flight jobs, and tracing events and textfile metrics at lifecycle boundaries. Health must advertise only the capture modes the installed runner implements, so a plan that needs window capture fails as unsupported until that mode lands. Test duplicate submission, lost replies, restart at each transition, oversized uploads and interrupted downloads through `bazel test`. The service stays independent of the Boss engine.

Task kind: project_task

Major deliverables:

1. Submit/status/watch/cancel lifecycle on the gRPC service with single-slot atomic admission, persisted acceptance and idempotency, explicit busy rejection, measured phase bounds and cleanup-aware terminal states.
2. Verified source overlay ingestion and resumable artifact/log streaming with bounded retention, plus failure-injection tests and tracing/metrics at lifecycle boundaries.
   Likely changed files:

- `tools/capture-service/src/jobs.rs` (new)
- `tools/capture-service/src/spool.rs` (new)
- `tools/capture-service/src/source.rs` (new)
- `tools/capture-service/src/artifacts.rs` (new)
- `tools/capture-service/src/metrics.rs` (new)
- `tools/capture-service/src/lib.rs`
- `tools/capture-service/src/main.rs`
- `tools/capture-service/Cargo.toml`
- `tools/capture-service/BUILD.bazel`
- `tools/capture-service/runner/BUILD.bazel`
- `tools/capture-service/tests/jobs.rs` (new)
- `tools/capture-service/tests/source.rs` (new)
- `Cargo.lock`
  Estimated size: ~13 files / ~1450 changed lines

Reasoning: Durable distributed state is the hard part here. Acceptance must be persisted before effects, a lost reply must reconcile on the same host, the original failure must survive a cleanup failure, and overlay bytes must be verified rather than trusting a caller hash. That justifies large. At ~1,450 lines this is the entry closest to the line limit, so the implementer should keep metrics thin and land nothing beyond the listed capability.
Scope: in-scope
Effort: large
Dependencies: Implement the owned Cube capture runner and watchdog

### Release and install the capture service across the fleet

Deploy the capture service to every fleet Mac as a second consumer of the existing release and installation tooling, following the 'Deployment and updates' and authentication sections of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. Before starting, check for open PRs that edit tools/remote-execution/nativelink/release/. At planning time the gated hub rollout work (mono#4938) and host-configuration rollout work (mono#4579) were in flight. The repo owner allows one NativeLink change at a time, so wait for them to merge and build on the result. Add a capture product release manifest for tools/release and a thin Buildkite release pipeline that publishes a signed darwin-arm64 bundle (service, runner, watchdog and capture helper) with pinned Cube, jj, Bazel and helper versions, reusing the existing signing and verification scripts and keeping one verified rollback version. Upload .buildkite/pipeline-capture-release.yml from .buildkite/pipeline.yml only for a main build with `CAPTURE_RELEASE=1`, gated by the repo owner's rollout block approval. Exclude `CAPTURE_RELEASE=1` builds from `boss-release-decide` so a capture rollout does not also launch a Boss release. Update .buildkite/steps/tests/mac_app_build_decision_test.py, including test_release_upload_and_verification_gates and trigger-condition coverage, for the new step count, keys and conditions. Read Darwin hosts from tools/remote-execution/nativelink/release/hosts.json through its existing validation; a separate capture config supplies port, repository allowlist, render requirements, capacity and retention. Extract only the narrow service-installation seam NativeLink's controller.py and install.py need to share (tools/remote-execution/nativelink/release/service_install.py), leaving NativeLink's drain, scheduler and health adapters unchanged and its regression tests passing. Install `com.brianduff.capture-service` and `com.brianduff.capture-watchdog` GUI LaunchAgents with their own labels, install root and transaction state; roll out to a canary then one host at a time (stage, verify, drain, install, restart, reconcile, smoke capture, roll back on failure). Provision capture-specific mTLS material through the existing protected deployment channel with overlap rotation, and generate the engine's endpoint manifest and trust bundle from the same inventory. The installer preflights the GUI session and privacy grants and reports each missing one by host. Granting Screen Recording to the installed helper identity is an owner-run prerequisite on each host, as is approving the rollout block step; the installer never automates consent. Write the operator runbook. If the live rollout has not run, state in the PR that the change ships inert and name the repo owner's rollout approval and per-host grants as the actions that make it live.

Task kind: project_task

Major deliverables:

1. Versioned signed darwin-arm64 service/runner/helper bundle published with tools/release and a capture release pipeline, with deployment hosts and engine endpoint inventory derived from the NativeLink hosts.json through a shared, narrowly generalized installation seam.
2. Canary then one-at-a-time rolling install with drain, verification smoke capture, rollback and recovery, capture-specific mTLS credential provisioning and rotation, permission preflight, and an operator runbook, covered by existing NativeLink regression tests and new capture deployment tests.
   Likely changed files:

- `tools/capture-service/release.toml` (new)
- `tools/capture-service/PROJECT.yaml` (new)
- `tools/capture-service/deploy/config.json` (new)
- `tools/capture-service/deploy/controller.py` (new)
- `tools/capture-service/deploy/install.py` (new)
- `tools/capture-service/deploy/com.brianduff.capture-service.plist` (new)
- `tools/capture-service/deploy/com.brianduff.capture-watchdog.plist` (new)
- `tools/capture-service/deploy/BUILD.bazel` (new)
- `tools/capture-service/deploy/tests/deploy_test.py` (new)
- `tools/remote-execution/nativelink/release/controller.py`
- `tools/remote-execution/nativelink/release/install.py`
- `tools/remote-execution/nativelink/release/service_install.py` (new)
- `tools/remote-execution/BUILD.bazel`
- `tools/remote-execution/tests/release_test.py`
- `.buildkite/pipeline-capture-release.yml` (new)
- `.buildkite/steps/capture-release.sh` (new)
- `.buildkite/pipeline.yml`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`
- `tools/boss/docs/runbooks/remote-screenshot-service.md` (new)
  Estimated size: ~19 files / ~1450 changed lines

Reasoning: This edits live NativeLink deployment code to extract a shared installation seam. A regression there takes down the build fleet, not just screenshots. It also adds signing, credential rotation and rollback for a second service. Large because the blast radius reaches existing CI capacity. It needs both the durable service and the signed helper because the release bundle ships both. Nineteen files, including the pipeline test that pins step count, keys and conditions. It must also wait for any other open NativeLink release change, because the repo owner allows one NativeLink change at a time.
Scope: in-scope
Effort: large
Dependencies: Add generic driven window capture, Connect durable capture jobs and artifact transfer

### Implement the portable capture client and router

Create tools/boss/capture-client/, an engine-independent library plus operator diagnostic binary, following the 'Router, health and kill switch' section of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. It must not import Boss engine state, worker types or spoke protocols; the engine will be its consumer. Load the generated endpoint inventory and the engine's client certificate, and reload both on change. Probe hosts lazily only while requests are pending, with jitter, deadlines and backoff (no permanent idle polling loop). Filter by readiness, capabilities, repository authorization and render profile, choose the least busy host with rotating ties, and on a busy rejection retry another compatible host within the caller's queue deadline. Write the chosen host and request mapping to a small durable journal owned by this crate before SubmitJob. After a lost reply, query the same host with the same idempotency key, and if that host is unreachable return OUTCOME_UNKNOWN with the request id. Never submit an accepted job to a second host. Implement source upload, WatchJob reconnect from cursor, cancel, and resumable artifact download with digest verification. Test against real loopback capture services with dead, busy, restarted and profile-mismatched hosts through `bazel test`. Widen capture-service and protocol Bazel visibility only to this crate.

Task kind: project_task

Major deliverables:

1. Engine-independent client/router crate with lazy health probing, readiness/capability/render-profile filtering, least-busy selection with rotating ties, busy-rejection retry on another host, and a durable request-to-host journal that never runs one accepted job on two hosts.
2. Source upload and result download streaming with reconnect, cancel and bounded telemetry, plus an operator diagnostic caller, exercised against real loopback services with dead, busy and restarted hosts.
   Likely changed files:

- `tools/boss/capture-client/Cargo.toml` (new)
- `tools/boss/capture-client/BUILD.bazel` (new)
- `tools/boss/capture-client/src/lib.rs` (new)
- `tools/boss/capture-client/src/main.rs` (new)
- `tools/boss/capture-client/src/router.rs` (new)
- `tools/boss/capture-client/src/journal.rs` (new)
- `tools/boss/capture-client/src/transfer.rs` (new)
- `tools/boss/capture-client/tests/router.rs` (new)
- `tools/capture-service/BUILD.bazel`
- `tools/capture-service/protocol/BUILD.bazel`
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)
  Estimated size: ~13 files / ~1200 changed lines

Reasoning: The client side relies on idempotency semantics the durable-jobs entry already defines and tests on the server. Its own rules are narrow: journal before submit, query the same host after a lost reply, report OUTCOME_UNKNOWN otherwise. That makes it medium rather than large. It needs only the service API, not the fleet deployment, so it runs in parallel with the release entry. Thirteen files, all in new or capture-owned paths.
Scope: in-scope
Effort: medium
Dependencies: Connect durable capture jobs and artifact transfer

### Add authenticated capture requests to the engine

Add the engine side of `boss capture` described in the 'Worker command' and 'Authentication and trust' sections of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. This PR has no CLI caller yet; its own engine tests are its evidence. Define the capture request and reply types in tools/boss/protocol/src/capture.rs. Add worker-only request variants for submit, status, watch, cancel, source upload chunk and result download chunk, with bounded chunk sizes. Submit also has a local-fallback authorization mode: it authorizes a local run only after a current remote-unavailable result for a matching source and plan, and never returns fleet secrets. Place request variants alphabetically: `Capture*`, `Cancel*` and `Download*` belong in tools/boss/protocol/src/wire/requests.rs before ReadCiJobLog; requests_tail.rs holds only variants from ReadCiJobLog onward. Add reply fixtures and exhaustive arms to tools/boss/protocol/src/wire/frontend_event_wire_tests.rs (every_variant_is_pinned) and preserve the request-ordering test. Register replay, admission and worker-access classifications directly in tools/boss/protocol/src/request_contract.rs and test them in request_contract_tests.rs, then wire dispatch, worker response sanitization and tier-matrix tests. The client replay adapter, frontend_event_kind.rs, read_admission/lane.rs and worker-policy/policy.rs already delegate to request_contract or FrontendEvent::variant_label(); they need no per-variant registration. Choose replay safety deliberately: submit is ordered and idempotent by request id, chunk reads are retryable, and cancel is idempotent. In tools/boss/engine/app/src/app/capture.rs, derive the worker and workspace identity from the authenticated worker connection. Check repository, source, plan, output-path confinement and job ownership on every operation, and route responses through the worker sanitization policy so host identities and credentials never reach the worker. Construct the tools/boss/capture-client router at engine startup from the installed endpoint manifest and trust bundle. If they are absent, report an explicit not-configured result. Add the `remote_screenshot_capture` engine feature flag, default ON. When it is off, new remote admissions and health probing stop and an explicit disabled result is returned. Status, cancel and cleanup for existing jobs keep working, and it never triggers a local launch. Do not add capture requests to the spoke worker-api/1 allowlist, because hub/spoke changes are a design non-goal; spoke-hosted workers receive the existing explicit method denial. Test authorization, confinement, sanitization, idempotent replay and kill-switch behavior through `bazel test`. Name the flag and its default in the PR body.

Task kind: project_task

Major deliverables:

1. Capture protocol types and a worker-only engine request family (submit, including the local-fallback authorization mode; status; watch; cancel; source upload chunk; result download chunk), with alphabetically placed request variants, pinned reply wire tests, and replay, admission and worker-access classification in the shared request contract.
2. Engine handlers that derive worker and workspace identity, enforce repository, source, plan, output and job-ownership confinement, sanitize responses, delegate routing to the capture client crate, and honor the default-on `remote_screenshot_capture` kill switch, proven by engine behavior tests.
   Likely changed files:

- `tools/boss/protocol/src/capture.rs` (new)
- `tools/boss/protocol/src/lib.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/requests_tail.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/capture.rs` (new)
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/tests/capture.rs` (new)
- `tools/boss/engine/app/src/metrics_init.rs`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/feature-flags/src/flags/remote_screenshot_capture.rs` (new)
- `tools/boss/capture-client/BUILD.bazel`
- `Cargo.lock`
  Estimated size: ~23 files / ~1150 changed lines

Reasoning: The current request contract centralizes replay, admission and worker-access classification; client/src/replay.rs, rpc-session-queue/src/frontend_event_kind.rs, app/read_admission/lane.rs and worker-policy/src/policy.rs no longer need per-variant edits despite BOSS_COORDINATOR.md's older sizing examples. The 21 named protocol, handler, policy, test, startup, flag, visibility and lockfile paths include both request halves and the exhaustive frontend-event wire test. Keep the conservative 23-file estimate to allow two integration files, still below 25. Large because this is the security boundary between workers and fleet credentials. This is the protocol-and-handler half of the repo's prescribed split; the CLI consumer is its own row.
Scope: in-scope
Effort: large
Dependencies: Implement the portable capture client and router

### Add the boss capture worker command

Implement the worker-facing `boss capture` command from the 'Worker command' section of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md, using the engine capture requests added by the engine entry. Add `--repo`, `--branch`/`--commit`, `--source remote|workspace`, `--profile boss`, `--plan`, repeatable `--state`, `--appearance`, `--size`, `--arg`, `--out-dir`, the build, capture and wait timeouts, and `--json`, plus `status`, `wait` and `cancel` subcommands. Implement the documented defaults. Resolve the source to one full SHA before submission. In remote mode, fail with `LOCAL_CHANGES_NOT_INCLUDED` when the working copy differs. Never guess `main`. In tools/boss/cli/src/capture_source.rs, encode workspace mode from one frozen jj working-copy tree against a fetchable base: changed regular files with bytes, mode and digest, safe relative symlinks, and deletions. Reject conflicts, submodules, unsupported entry types, absolute or traversing paths and symlink escapes, and never push. Print phase progress and the request id. Ctrl-C requests cancellation and reports whether cleanup completed. Map outcomes to exit codes 0, 2-8 and 130. In tools/boss/cli/src/capture_download.rs, create the output directory with restrictive permissions inside the workspace, download into partial files, verify size, digest and PNG dimensions, then rename atomically, never overwriting unrelated files. Write `manifest.json` and bounded phase logs. Implement `--local --after-unavailable <request-id>` using the engine's authorization mode. It runs only a version-pinned installed runner, reports a required installation instead of building a substitute, and prints the warning that local windows may appear. Test argument validation, snapshot encoding and rejection cases, exit-code mapping, interrupted downloads and fallback refusal through `bazel test` against an isolated engine.

Task kind: project_task

Major deliverables:

1. `boss capture` with the documented arguments and defaults plus `status`, `wait` and `cancel` subcommands, phase progress, reconnect by request id, and the documented exit codes, calling only the engine capture requests.
2. Workspace source snapshots encoded from one frozen jj working-copy tree with strict rejection rules, atomic verified image download into a confined output directory, and the explicit `--local --after-unavailable` fallback, proven through CLI behavior tests against an isolated engine.
   Likely changed files:

- `tools/boss/cli/src/capture.rs` (new)
- `tools/boss/cli/src/capture_source.rs` (new)
- `tools/boss/cli/src/capture_download.rs` (new)
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/lib.rs`
- `tools/boss/cli/tests/capture.rs` (new)
- `tools/boss/cli/BUILD.bazel`
- `tools/boss/cli/Cargo.toml`
- `Cargo.lock`
  Estimated size: ~9 files / ~1050 changed lines

Reasoning: A consumer of engine requests that already exist and are tested. The engine re-checks confinement and ownership, so the CLI's correctness risk is contained to snapshot encoding and file handling. Medium. The subtle parts are freezing one jj tree, rejecting unsupported entries instead of approximating, and never overwriting unrelated files in the output directory. Nine files.
Scope: in-scope
Effort: medium
Dependencies: Add authenticated capture requests to the engine

### Verify the real worker-to-fleet capture path

Add and run the end-to-end fleet acceptance campaign from the 'Observability and acceptance' section of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. Workers cannot reach fleet hosts directly, so the campaign runs from a gated Buildkite pipeline. It is uploaded from .buildkite/pipeline.yml only for a main build with `CAPTURE_ACCEPTANCE=1` and waits at a block step the repo owner approves, using the same trigger, gating and `boss-release-decide` exclusion pattern as the feasibility probe pipeline. Exercise the genuine path `boss capture` -> isolated engine -> mTLS capture service -> real Cube -> cached Bazel -> real Boss capture -> cleanup -> worker download -> `boss attach`, and separately drive the small GUI fixture through the generic driver and helper path. Cover cold and warm builds without cache busting, pushed-commit and workspace-overlay before/after provenance, every requested state, dead-host routing, concurrent workers, app hang, service and watchdog restart, engine restart and cancelled transfer. After each destructive case verify zero remaining job leases, processes, bundles and LaunchServices registrations, then run another successful request on that host. Keep an unrelated app instance running to prove cleanup does not kill by bundle name. Repeat success/hang/recovery at least ten times per tested configuration and smoke-capture every inventory Mac. These cases need owner-run host actions: approving each run, rebooting a chosen host for reboot recovery, and revoking and restoring the helper's Screen Recording grant on one host for the permission-denial case. Request each through a blocked question naming the host and action. Record a case the owner declines as not run, never as passed. Run tests through `bazel test` where the sandbox allows it. Where real host access is required, use the installed service's bounded operational canary through the normal CLI, never an unsandboxed test binary. Record dated counts, measured peaks and the chosen production margins in tools/boss/docs/investigations/remote-screenshot-fleet-acceptance.md, keeping operational measurements separate from Bazel test results. If an invariant fails, report it and fix it in the owning component before the guidance migration proceeds.

Task kind: project_task

Major deliverables:

1. Gated fleet acceptance job that drives the real `boss capture` CLI through an isolated engine to installed fleet services for both Boss and the generic GUI fixture, covering failure, restart and reboot cases with at least ten repeated cleanup cycles per tested configuration and a smoke capture on every inventory Mac.
2. Dated acceptance report with measured peaks, chosen production margins, before/after provenance checks, registered image evidence and a rollout verdict. A failed invariant blocks the guidance migration and is fixed in the owning capability. Owner-run host actions are named and recorded.
   Likely changed files:

- `tools/capture-service/tests/fleet_acceptance.py` (new)
- `tools/capture-service/tests/BUILD.bazel` (new)
- `.buildkite/pipeline-capture-acceptance.yml` (new)
- `.buildkite/steps/capture-acceptance.sh` (new)
- `.buildkite/pipeline.yml`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`
- `tools/boss/docs/investigations/remote-screenshot-fleet-acceptance.md` (new)
- `tools/boss/docs/runbooks/remote-screenshot-service.md`
  Estimated size: ~8 files / ~700 changed lines

Reasoning: The code is a moderate harness plus a pipeline that copies the feasibility probe's gating and trigger pattern. Most of the effort is running the campaign on real hosts and interpreting results, and defects it finds are fixed in the owning entry rather than here, so medium. It is separate because mocks cannot validate GUI grants, launch attribution, host recovery or the full artifact round trip. It joins the deployment and worker-command paths.
Scope: in-scope
Effort: medium
Dependencies: Add the boss capture worker command, Release and install the capture service across the fleet

### Make remote capture the worker guidance default

Switch repository worker and coordinator guidance from local-first app capture to `boss capture`, after the fleet acceptance report records a passing verdict, following the 'Worker command' section of tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md. In BOSS.md, replace the isolated `bazel run //tools/boss/app-macos:Boss -- --capture-to` recipe with `boss capture` examples for a pushed branch, a pinned before commit and the unpublished working copy (`--source workspace`), how to read `.boss-captures/<request>/` and `manifest.json`, how to act on each exit code, and `boss attach`. Keep local capture only as the explicit `--local --after-unavailable` fallback, with its warning, and for spoke-hosted workers that cannot use `boss capture` yet. Update BOSS_COORDINATOR.md so briefs point at the BOSS.md recipe. It currently cites a `.claude/CLAUDE.md` that does not exist. Reconcile AGENTS.md's 'Running Boss itself' section and the 'Agent capture' section of tools/boss/app-macos/README.md so neither presents the local launch as the routine path. Update the usage comment in tools/boss/app-macos/Sources/BossCapture.swift and the service runbook's worker section. Change the worker-facing launch-guard reason in tools/boss/engine/driver/src/claude.rs and the AgentLaunchRefusal display message in tools/boss/engine/app/src/app/agent_launch_guard.rs to prescribe `boss capture` as the routine screenshot path. Keep the isolated local recipe only in the explicit unavailable-service fallback and spoke-hosted worker guidance. Update tools/boss/engine/core/src/conformance/goldens/settings_standard.json.golden, the launch_guard_reason_names_the_isolated_alternative assertions in tools/boss/engine/worker-settings/src/workspace_files/tests/launch_guard.rs, and refusal_message_is_actionable in agent_launch_guard.rs: replace assertions requiring `--capture-to` in the routine messages with assertions for `boss capture`, while preserving engine-isolation checks and coverage for the two supported local cases. Verify that rendered worker guidance includes the canonical BOSS.md recipe and that no remaining instruction triggers a routine laptop app launch.

Task kind: project_task

Major deliverables:

1. Remote-first worker guidance in BOSS.md with `boss capture` before/after examples for pushed and unpublished source, output inspection, `boss attach` and actionable failures, with local capture retained only for the explicitly authorized unavailable-service fallback and spoke-hosted workers.
2. Reconciled coordinator, repository and app capture notes plus engine launch-guard messages that direct workers to `boss capture`, with golden and assertion updates proving the remote default while retaining the explicit unavailable-service fallback and spoke-hosted local recipe.
   Likely changed files:

- `BOSS.md`
- `AGENTS.md`
- `BOSS_COORDINATOR.md`
- `tools/boss/app-macos/README.md`
- `tools/boss/app-macos/Sources/BossCapture.swift` (usage comment only)
- `tools/boss/docs/runbooks/remote-screenshot-service.md`
- `tools/boss/engine/driver/src/claude.rs`
- `tools/boss/engine/app/src/app/agent_launch_guard.rs`
- `tools/boss/engine/core/src/conformance/goldens/settings_standard.json.golden`
- `tools/boss/engine/worker-settings/src/workspace_files/tests/launch_guard.rs`
  Estimated size: ~10 files / ~350 changed lines

Reasoning: Ten targeted guidance, engine-message, golden and assertion edits, with no change to launch authorization. Small because the capture behavior already exists and was accepted on the fleet. The launch-guard messages and their pinned text must move with the documentation so a blocked worker is not redirected to routine local capture. It must land last, after fleet acceptance. This is a dedicated guidance PR rather than a footnote on the engine change.
Scope: in-scope
Effort: small
Dependencies: Verify the real worker-to-fleet capture path

Non-blocking merge-order hints:

- Add generic driven window capture / Connect durable capture jobs and artifact transfer: Both edit tools/capture-service/runner/BUILD.bazel (the window-capture entry also adds a module to runner/src/lib.rs). Either order works; whichever lands second rebases a small mechanical conflict in that BUILD file.
- Release and install the capture service across the fleet / Add authenticated capture requests to the engine: Both can be in flight at once after durable jobs and the router. Fleet release edits .buildkite/pipeline.yml and NativeLink release files, and the engine entry edits Boss protocol and engine files, so they share no files. Either order works.
