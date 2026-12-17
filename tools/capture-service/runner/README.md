# Owned capture runner

`capture-runner` owns one job from Cube acquisition through verified cleanup.
The service consumer must keep its host slot unavailable until the journal is
`Complete`. A failed capture may be complete for cleanup purposes; inspect
`failure` separately. `Quarantined`, unreadable journals, and incomplete jobs
block admission. The [capture service](../README.md) is the authenticated
consumer: it starts a supervisor and a watchdog process for each job.

Configure a dedicated Cube repository under `<service-root>/cube`, using
`CUBE_DATA_DIR` for Cube's normal repository setup commands. Do not point this
at a worker pool. Run the supervisor and `watch-host` as separate agents in the
fleet user's GUI session, with launchd restart enabled. Use an absolute,
version-pinned installed runner and Cube, Bazel, and jj executables.

An operational canary on that fleet host is:

```sh
/opt/capture/capture-runner watch-host --service-root /var/tmp/capture-service
/opt/capture/capture-runner run-once \
  --service-root /var/tmp/capture-service --job canary-unique-attempt \
  --repo mono --revision <full-commit-sha> \
  --plan /opt/capture/profiles/boss.json \
  --cube /opt/capture/cube --bazel /opt/homebrew/bin/bazel \
  --jj /opt/homebrew/bin/jj
```

The first command is the independent long-lived watchdog, normally managed by
launchd. Run-once also starts a watchdog for its own job. It exits successfully
only after capture and cleanup both succeed. Inspect the retained
`jobs/<job>/ownership.json`, command logs under `control/`, and PNGs under
`output/`. A fresh job key prevents accidental replay. After a supervisor or
host restart, the watchdog reconciles existing journals before new admission.

Cube, Bazel, jj and the bundle tools receive only `PATH`, `USER`, `LANG`,
`TMPDIR`, `DEVELOPER_DIR` and `HOME=<service-root>/home` (plus
`CUBE_DATA_DIR` for Cube). Put repository credentials and host Bazel
cache or executor settings (`.bazelrc`) under that home; nothing else from the
supervisor's environment reaches them.

The built app is unpacked directly, preserving its bundle ID and signature;
the rules_apple launcher is not invoked. The app receives a private HOME,
TMPDIR and Boss socket, `BOSS_ENGINE_AUTOSTART=0`, and no inherited events
socket. The bundled profile supports app-produced PNGs, which stay the default
for Boss. Unsupported fixtures fail explicitly.

A window capture state runs a bounded driver from the repository and then the
signed [capture helper](../macos/README.md), which documents the driver
contract, failure codes and privacy grants. Such plans need
`--capture-helper <path> --capture-team-id <team id>` on `run-once`; the runner
verifies the helper's signature before launching anything.

A job is prepared under `staging/` and renamed into `jobs/` only once its
tools and ownership journal are durable. A recorded process that has exited is
dropped from the journal; if its PID now names another process, that is kept as
evidence in `reused_pids` and the new process is never signalled.

Journal replacement fsyncs both file and directory. Every external command
starts in a private control directory and waits for an identity-specific,
durable permit. Cleanup holds the same job lock as execution, terminates only
owned process identities, unregisters exact bundle paths with readback,
removes runtime state, and checks the exact lease and remaining processes.
Unregistering also requires that other registrations of the staged bundle's
identifier survive; changes to other apps' registrations are ignored.
Bazel servers, output bases and caches remain reusable infrastructure.

The run-once ceiling is two hours, individual state deadlines come from the
plan, the heartbeat grace is 30 seconds, and cleanup has a separate 60-second
deadline. The watchdog gives a live supervisor 10 seconds past a deadline to
stop its own command and record the failure. Cleanup left unfinished by a dead
supervisor gets two fresh attempts once its deadline has passed, then the job is
quarantined. These are diagnostic bounds from the design, not measured production
margins. Command stdout/stderr are each capped at 64 MiB with explicit failure.
Artifact retention and spool admission limits belong to the service consumer.
Do not delete a quarantined journal or its lock to force admission: repair the
reported external failure, then rerun cleanup on that job:

```sh
/opt/capture/capture-runner recover --job /var/tmp/capture-service/jobs/<job>
```

Recovery takes the job lock and clears the quarantine only if cleanup verifies
complete.

`bazel test //tools/capture-service/runner:lifecycle_test` exercises durable
transitions, lost replies, setup failure, cleanup ordering, reparenting, PID
reuse, real gated subprocesses, hangs, and independent watchdog recovery.
`driver_test` covers window capture with shell stand-ins for the app, driver and
helper; the manual `gui_test` uses the real helper and a fixture app.
The operational canary additionally requires a provisioned fleet GUI host;
unit tests do not establish display availability, privacy grants, or image
appearance. The recorded exact-path LaunchServices procedure is in the
[fleet feasibility report](../../boss/docs/investigations/remote-screenshot-fleet-feasibility.md).
