# Fleet Capture Feasibility Probe

Read-only fleet probe for validating the macOS GUI session, display, render-profile, isolated Boss capture, and path-specific LaunchServices cleanup assumptions in the [remote screenshot service design](../../boss/docs/designs/remote-screenshot-service-capture-app-screenshots-on-ci-fleet-macs-instead-of-the-owner-s-laptop.md).

Workers run inside Cube workspaces on the owner's laptop and cannot reach the CI fleet Macs directly. This probe runs from Buildkite on `main`, gated by an explicit `block` step that the repo owner approves before each run.

## Safety and isolation

- **Ships inert:** Nothing runs on normal PR, merge-queue, scheduled, or webhook builds. A run starts only when explicitly triggered on `main` with `CAPTURE_FEASIBILITY=1` and approved at the Buildkite `block` step.
- **No host mutations:** Never reboots, locks, or sleeps a host, never modifies privacy/TCC grants, and never stops or modifies NativeLink.
- **Serialized with NativeLink rollouts:** The hub driver runs on the `nativelink-grafana` queue (`headcrash`) with `concurrency: 1` and `concurrency_group: mono-nativelink-workers`, reusing the existing `NATIVELINK_DEPLOY_SSH_KEY` and `NATIVELINK_DEPLOY_KNOWN_HOSTS` secrets with the same pinned SSH options (`BatchMode=yes`, `StrictHostKeyChecking=yes`, `IdentitiesOnly=yes`, `UserKnownHostsFile`).
- **Isolated Boss capture:** Stages `Boss.app` in a probe-owned temporary directory, launches it into `gui/<uid>` via a transient launchd plist with a probe-private `BOSS_SOCKET_PATH`, `BOSS_ENGINE_AUTOSTART=0`, and no `BOSS_EVENTS_SOCKET`, boots out the transient job, unregisters only that exact bundle path via `lsregister -u <path>`, reads back `lsregister -dump` to confirm absence while leaving any unrelated registrations untouched, and deletes the temporary directory.

## Starting a run

Start a manual Buildkite build on `main` with `CAPTURE_FEASIBILITY=1`:

```sh
bk build create -p mono -b main -e CAPTURE_FEASIBILITY=1
```

Pipeline stages:

1. `select capture feasibility probe` uploads `.buildkite/pipeline-capture-feasibility.yml` (ordinary verification steps and `boss-release-decide` are skipped).
2. `capture-feasibility-build-boss` builds `//tools/boss/app-macos:Boss` on the `macos-arm64` queue and uploads `Boss.zip` plus its SHA-256 sidecar.
3. `capture-feasibility-approve` pauses at a `block` step for the repo owner to approve running the probe on the fleet.
4. `capture-feasibility-run` runs `run_probe.py` on `headcrash` (`nativelink-grafana` queue), probing every `darwin-arm64` entry in `tools/remote-execution/nativelink/release/hosts.json` and uploading per-host and summary artifacts.

## Reading the artifacts

Each run uploads artifacts under `capture-feasibility-artifacts/<build-number>-<commit>/reports/`:

- `summary.md` — Markdown matrix of all `darwin-arm64` hosts (console user, Aqua session, screen lock, display count, macOS/Xcode versions, isolated capture result/timing/PNG dimensions, LaunchServices readback status, errors).
- `summary.json` — Machine-readable summary and aggregate counts.
- `hosts/<host>.json` — Full per-host envelope containing driver status, remote staging cleanup confirmation, and the complete host `probe.py` report (`console_session`, `power_and_lock`, `displays`, `versions`, `render_profile`, `boss_capture`, `launch_services`, `cleanup`).

List and download artifacts from a completed Buildkite build:

```sh
bk artifacts list -p mono -b <build-number>
bk artifacts download -p mono -b <build-number> "capture-feasibility-artifacts/*/reports/*" /tmp/capture-feasibility-reports
```

## Running unit tests locally

```sh
bazel test //tools/capture-service/feasibility:probe_test //.buildkite/steps/tests:mac_app_build_decision_test //.buildkite/steps/tests:execlog_config_test //.buildkite/steps/tests:bazel_step_flags_test //.buildkite/steps/tests:nativelink_pipeline_test
```
