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

This design selects an architecture from repository inspection. It does **not** claim to have tested the fleet, reproduced the laptop incident, or compared protocol performance. The first implementation entry validates the selected GUI/session and cleanup assumptions; it is a feasibility gate before the dependent implementation starts, not a comparative study that can retroactively prove this is the best architecture.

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

```text
worker workspace: boss capture
        | existing authenticated Boss worker connection; bounded source/result chunks
        v
Boss engine: worker authorization + capture router library
        | independent capture.v1 gRPC, mutual TLS
        v
one selected fleet Mac: capture service + independent watchdog LaunchAgents
        | dedicated Cube pool; Bazel build; tracked job runner
        v
real app + optional signed GUI helper -> validated PNGs + logs + manifest
        | verified cleanup, then result download through engine
        v
worker workspace: .boss-captures/<request>/ -> boss attach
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

The acceptance campaign uses the genuine `boss capture -> isolated engine -> mTLS service -> real Cube -> cached Bazel -> real Boss capture -> cleanup -> worker download -> boss attach` path on fleet Macs. It also drives a small real GUI fixture through the generic driver/helper path. Record cold/warm behavior without cache busting, before/after source provenance, every requested state, permission denial, dead-host routing, concurrent workers, app hang, service/watchdog restart, engine restart, cancelled transfer, and reboot recovery. Verify zero remaining job leases/processes/bundles/registrations after each destructive case, then run another successful request on that host. Preserve an unrelated app instance to prove cleanup did not kill by bundle name. Repeat success/hang/recovery cycles at least ten times per tested configuration and run a smoke capture on every inventory Mac; record counts and actual results.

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

Breakdown size: 10 entries (10 in-scope, 0 deferred) — the work separates fleet feasibility, service transport, owned execution, generic GUI capture, durable jobs, deployment, routing, the worker command, real fleet acceptance and the requested guidance migration into reviewable capabilities.

The enforced PR limit is 30 files; these estimates target at most 25 and at most 1,500 changed lines including tests and build plumbing. Existing paths below were inspected; paths under the new capture directories are proposed. New crates include manifests and generated lockfile maintenance, with `MODULE.bazel.lock` changed only if dependency facts change. No task relies on a bypass. Entries 6 and 7 can run in parallel after entry 5: their release/host files and router files are separate. Entries 2–5 deliberately serialize their shared service integration files; later work must preserve and forward-port earlier changes. Entry 8 follows entry 7; entry 9 joins deployment and the worker path; entry 10 follows acceptance. No implementation work is scheduled by this design PR itself.

### Validate fleet GUI and cleanup prerequisites

Scope: validate the selected architecture on the real fleet using existing Boss capture, Cube and signing tooling; record what each Mac supports and whether path-specific cleanup is observable. This is a validation study, with failure requiring a design amendment before the dependent implementation, not a paper simulation or an alternative-selection experiment.

**Major deliverables:**

1. Per-host GUI/display/login/permission and tool-version matrix, real Boss captures, build/capture timing and byte measurements, and a verified LaunchServices unregister/recovery procedure.
2. Explicit pass/fail evidence and any required amendment to the chosen design; do not claim an Apple utility proves permissions for the future signed helper.

**Likely changed files:**

- `tools/boss/docs/investigations/remote-screenshot-fleet-feasibility.md` (new)
- `tools/boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md`

Estimated size: ~2 files / ~300 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Establish the independent capture API and authenticated service

Scope: create the protocol crate and its minimal service consumer with a working authenticated Health endpoint and operator diagnostic caller. They form one exercised transport boundary; job methods return explicit unavailable until the durable runner is connected, and it has no worker guidance or fleet rollout yet.

**Major deliverables:**

1. Capture contract, plan validation and generated tonic/prost bindings, built using the existing toolchain and minimal visibility.
2. Service/diagnostic command with mutual TLS identity validation and capability negotiation, proven with real loopback transport and compatibility tests.

**Likely changed files:**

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

Estimated size: ~15 files / ~1,050 changed lines

Effort hint: large

Dependencies: Validate fleet GUI and cleanup prerequisites

Scope: in-scope

### Implement the owned Cube capture runner and watchdog

Scope: build a reusable host lifecycle crate with an installed run-once diagnostic entry that performs real Cube acquisition, source positioning, Bazel artifact launch, app-produced capture and verified cleanup. The watchdog and durable ownership records are part of this capability; a runner that only cleans up on normal return is not complete.

**Major deliverables:**

1. Cube ownership/reconciliation, pinned-source build and tracked app/fixture execution, including the isolated Boss profile.
2. Independent watchdog, identity-fenced termination, bundle unregister, lease verification and quarantine, with crash/hang/restart tests and an operational real-capture check.

**Likely changed files:**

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

Estimated size: ~16 files / ~1,400 changed lines

Effort hint: large

Dependencies: Establish the independent capture API and authenticated service

Scope: in-scope

### Add generic driven window capture

Scope: implement the signed macOS helper and runner adapter for a repository-owned state driver followed by capture of the tracked app's selected window. Exercise the adapter with a real small GUI fixture; retain Boss's existing app-produced image path.

**Major deliverables:**

1. Window selection, ScreenCaptureKit output and permission/readiness diagnostics with stable helper identity.
2. Driver/control-pipe integration and GUI fixture tests for correct state, ambiguity, denial and timeout; document the exact grants required by each driver mode.

**Likely changed files:**

- `tools/capture-service/macos/BUILD.bazel` (new)
- `tools/capture-service/macos/Sources/CaptureHelper.swift` (new)
- `tools/capture-service/macos/Info.plist` (new)
- `tools/capture-service/macos/Tests/CaptureHelperTests.swift` (new)
- `tools/capture-service/macos/Fixtures/CaptureFixture.swift` (new)
- `tools/capture-service/runner/src/driver.rs` (new)
- `tools/capture-service/runner/src/lib.rs`
- `tools/capture-service/runner/BUILD.bazel`
- `tools/capture-service/runner/tests/driver.rs` (new)

Estimated size: ~9 files / ~1,050 changed lines

Effort hint: large

Dependencies: Implement the owned Cube capture runner and watchdog

Scope: in-scope

### Connect durable capture jobs and artifact transfer

Scope: connect the runner to the gRPC service with single-slot atomic admission, durable idempotency, source uploads, restart reconciliation and resumable results. The service's diagnostic caller exercises a complete remote job and recovery; this remains independent of the Boss engine.

**Major deliverables:**

1. Submit/status/watch/cancel lifecycle with persisted acceptance, busy handling, measured bounds and cleanup-aware terminal states.
2. Validated source overlay ingestion and artifact/log streaming with bounded retention, plus failure-injection tests and tracing/metrics at lifecycle boundaries.

**Likely changed files:**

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

Estimated size: ~13 files / ~1,450 changed lines

Effort hint: large

Dependencies: Add generic driven window capture

Scope: in-scope

### Release and install the capture service across the fleet

Scope: add capture as a second consumer of existing release and fleet installation mechanisms, with its own LaunchAgents, identity and recovery state. Generalize only the narrow installation seam needed for both services; this is not a rewrite of the NativeLink controller. The PR includes the signed release and approved rollout procedure, with live rollout evidence when available and explicit inert disclosure otherwise.

**Major deliverables:**

1. Versioned signed bundle publication and inventory-derived capture deployment/endpoints using shared checksum/signature/SSH mechanics.
2. Canary and rolling install/drain/rollback/recovery, credential provisioning/rotation, permission preflight and runbook, covered by existing NativeLink regression tests and new capture deployment tests.

**Likely changed files:**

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
- `tools/remote-execution/nativelink/release/service_install.py` (new shared seam)
- `tools/remote-execution/BUILD.bazel`
- `tools/remote-execution/tests/release_test.py`
- `.buildkite/pipeline-capture-release.yml` (new)
- `.buildkite/steps/capture-release.sh` (new)
- `.buildkite/pipeline.yml`
- `tools/boss/docs/runbooks/remote-screenshot-service.md` (new)

Estimated size: ~18 files / ~1,400 changed lines

Effort hint: large

Dependencies: Connect durable capture jobs and artifact transfer

Scope: in-scope

### Implement the portable capture client and router

Scope: implement the engine-independent client/router library and operator diagnostic caller against the real service API, with generated endpoint configuration, engine credential loading, least-busy selection and durable acceptance reconciliation. The diagnostic caller is for service integration tests and operators; workers will use only the Boss command.

**Major deliverables:**

1. Health/profile filtering, atomic-admission retry and durable request-to-host mapping with no duplicate execution after ambiguous acceptance.
2. Source/result streaming, reconnect/cancel behavior and bounded telemetry, exercised against real loopback services with dead/busy/restarted hosts.

**Likely changed files:**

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

Estimated size: ~13 files / ~1,200 changed lines

Effort hint: large

Dependencies: Connect durable capture jobs and artifact transfer

Scope: in-scope

### Expose boss capture through the authenticated engine

Scope: integrate the portable router with a compact Boss request family and implement the concrete worker CLI, including immutable workspace snapshots, progress, downloads and deliberate fallback. Keep engine handlers thin and request chunks bounded; route orchestration remains in the client crate. Include the default-on runtime kill switch in this same capability.

**Major deliverables:**

1. Authenticated worker submit/status/cancel/transfer operations with source/job/output confinement, response sanitization, replay classification and the runtime kill switch.
2. `boss capture` arguments/defaults, source snapshot encoding, wait/reconnect and exit codes, atomic image download and explicit local fallback, proven through CLI/engine behavior tests.

**Likely changed files:**

- `tools/boss/protocol/src/capture.rs` (new)
- `tools/boss/protocol/src/lib.rs`
- `tools/boss/protocol/src/wire/requests_tail.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/capture.rs` (new)
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/frontend_event_kind.rs`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/feature-flags/src/flags/remote_screenshot_capture.rs` (new)
- `tools/boss/cli/src/capture.rs` (new)
- `tools/boss/cli/src/capture_source.rs` (new)
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/lib.rs`
- `tools/boss/cli/src/main.rs`
- `tools/boss/cli/tests/capture.rs` (new)
- `tools/boss/cli/BUILD.bazel`
- `tools/boss/capture-client/BUILD.bazel`
- `Cargo.lock`

Estimated size: ~24 files / ~1,450 changed lines

Effort hint: large

Dependencies: Implement the portable capture client and router

Scope: in-scope

### Verify the real worker-to-fleet capture path

Scope: add and execute the fleet acceptance job through the actual Boss CLI and isolated engine, exercising both Boss and the generic GUI fixture against installed services. This is a separate integration campaign because mocks cannot validate GUI grants, launch attribution, host recovery or the complete artifact round trip.

**Major deliverables:**

1. Genuine end-to-end and failure/restart campaign, with ten repeated cleanup cycles per tested configuration, smoke coverage of every Mac and verified before/after provenance.
2. Dated measurements, effective production margins, registered image evidence and rollout verdict; a failed invariant blocks the guidance migration and is fixed in the owning capability.

**Likely changed files:**

- `tools/capture-service/tests/fleet_acceptance.py` (new)
- `tools/capture-service/tests/BUILD.bazel` (new)
- `.buildkite/pipeline-capture-acceptance.yml` (new)
- `.buildkite/steps/capture-acceptance.sh` (new)
- `tools/boss/docs/investigations/remote-screenshot-fleet-acceptance.md` (new)
- `tools/boss/docs/runbooks/remote-screenshot-service.md`

Estimated size: ~6 files / ~650 changed lines

Effort hint: large

Dependencies: Release and install the capture service across the fleet; Expose boss capture through the authenticated engine

Scope: in-scope

### Make remote capture the worker guidance default

Scope: replace the local-first recipes in repository worker/coordinator guidance with `boss capture`, including unpublished source capture, output inspection, `boss attach`, actionable failures and the explicitly authorized unavailable-service fallback. This is the requested dedicated worker-interaction guidance PR, after the real path is accepted.

**Major deliverables:**

1. Consistent remote-first worker guidance and before/after examples, with local capture retained only as an explicit fallback and no instructions that trigger routine laptop app launches.
2. Reconciled coordinator/app capture notes and fixture examples so an older recipe does not silently override the new default; verify rendered worker guidance includes the canonical `BOSS.md` recipe.

**Likely changed files:**

- `BOSS.md`
- `AGENTS.md`
- `CLAUDE.md`
- `.claude/CLAUDE.md`
- `BOSS_COORDINATOR.md`
- `tools/boss/app-macos/Sources/BossCapture.swift` (usage comment only)
- `tools/boss/docs/runbooks/remote-screenshot-service.md`

Estimated size: ~7 files / ~230 changed lines

Effort hint: small

Dependencies: Verify the real worker-to-fleet capture path

Scope: in-scope
