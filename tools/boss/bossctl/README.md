# bossctl

`bossctl` is the Boss-only control CLI for the Boss V2 engine. It is the
low-level admin and coordinator counterpart to the user-facing `boss`
command: where `boss` manages the _work taxonomy_ (products / projects /
tasks / chores), `bossctl` owns the _control verbs_ used to inspect and
steer the running system — worker sessions, the dispatch pipeline,
engine metrics, the remote-host registry, and diagnostic logs.

It is deliberately privileged. `bossctl` is run by the coordinator
session inside the Boss libghostty pane; worker sessions do not have it
on `PATH`, and that absence is part of how the engine distinguishes
Boss-tier requests from ordinary worker traffic.

## Architecture

`bossctl` uses a shared `clap` command surface for offline diagnostics and keeps its engine-facing commands in the main executable.

- **Offline helper.** `logs`, `dispatch tail|stats|diagnose|ghost-active`, `dispatch state --history`, `doctor tmux`, and `enrollment` execute in `bossctl-offline`. Bossctl replaces its process with the helper and forwards the original arguments, standard streams, signals, and exit status. Diagnostics read log files and open existing `state.db` read-only without migrations. Enrollment retains its existing writes to the separate host-credential directory. No engine connection or autostart is needed.
- **Engine commands.** Steering verbs use the engine connection. `review show|batches|report|live-batches|stats` and `comments list|show|runs` are typed reads on the engine's client API, so they need a running engine that answers; while the `client_operator_api` flag is off (`bossctl flags set client_operator_api off`) they read `state.db` directly. The remaining database-backed commands still use their existing database paths. Plain `dispatch state` uses the live engine; only `--history` selects the offline helper.

The app bundle and installer place `bossctl-offline` beside `bossctl`. Set `BOSSCTL_OFFLINE_BIN` to override the helper path in development or tests. A missing or unexecutable helper exits 1 and names the attempted path. Help and argument errors remain available without the helper. Reports over unreadable dispatch records retain exit code 3.

A recurring concern is **worker reference resolution**: an `agent`
argument may be a run id, a numeric slot id, a crew name (e.g. `Riker`,
matched case-insensitively over currently-live slots), or a friendly
work-item id (`T42`, `P7`). Names and slot ids resolve only against live
slots so a typo cannot silently match a closed run; bare run ids may
fall through to the persisted historical `WorkRun` record.

`selected-product` answers the question that reference resolution
cannot answer on its own: **which product is the operator looking at?**
Short IDs are scoped per product, so resolving one against the wrong
product does not fail — it returns a real row, with a real status and a
real PR, for the wrong work item. The macOS app reports its product
chooser to the engine (`report_selected_product`, accepted only from the
registered app session) and the engine is the system of record; this
verb reads it back. It never falls back to a default or first product:
when there is no answer it exits non-zero with the specific case
(`app_not_connected`, `no_selection`, `product_unknown`), because a
guess here is worse than a refusal. The selection is in-memory and
session-scoped, so it dies with the app that reported it rather than
outliving the UI it describes.

`flags` lists and changes engine feature flags (`flags list`, `flags set <key>
<on|off>`, `flags unset <key>`), including the token-experiment switches and
their `<key>_ab_split` splits. It is a thin client over the same engine RPCs
the macOS Feature Flags pane uses, so the engine's one flag store stays the
only source of truth; each change is logged by the engine with its source.
See [token experiments](../docs/token-experiments.md).

`hosts list|show|add|probe|tag add|tag remove|enable|disable|remove` use the typed local engine API. These commands need a responding engine; an unavailable API or an older engine without the operation exits with an error instead of opening the database. `--state-root` selects the engine in that directory, and conflicting socket/database overrides are refused.

`update [--check]` asks the running macOS app to check, download, verify, install, and restart Boss (the app plus the bundled engine and CLIs) to the latest release. It works unattended with a sheet open or the screen locked: the app replies immediately, then stages the update, arms the relaunch helper, saves unsent composer text and idea drafts, and exits without using AppKit quit. `--check` reports the current and available versions and does not download, even when automatic updates are on. `--json` prints `{status, from, to, attempt, reason}` on stdout; progress goes to stderr. The command waits until the replacement app has registered with the new engine at the target version, honouring `--engine-max-wait` and `--no-retry`. If the app is not running it exits 1 and names `open -a Boss`. A development build, an unwritable install, a previously rolled-back version, or an app too old to support the request is refused with the reason. The `operator_app_update` flag (default on) is the kill switch; turning it off restores the previous refusal.

The engine runs SSH/SCP provisioning for `hosts add` and `hosts probe`, using its SSH environment and non-interactive authentication. Configure credentials and host trust before adding a host that would otherwise prompt. The `wrapper_push.version` in JSON output is the engine's wrapper version. `--skip-wrapper-push` still registers an enabled, unverified host without contacting it.

Both runtime switches default on: turning `client_operator_api` off selects the previous database implementation for all hosts commands; turning `operator_host_provisioning` off selects terminal provisioning for add/probe only. These fallbacks require an explicit disabled-by-flag response from the engine.

`metrics list|show|github|host|reset`, `executions prune`, `attachments sweep`, and `codex-homes|grok-homes|agy-homes sweep` also use the typed local engine API. The engine reads and resets its own metrics and runs each on-demand retention pass itself, serialized with the hourly passes. These commands now need a responding engine; an unavailable API or an older engine without the operation is an error, not a reason to open the database. `--state-root` selects the engine in that directory (except `metrics show --live` and `metrics reset`, which keep their socket-only behaviour).

Turning `client_operator_api` off selects every command's previous implementation: the database for the metrics reads, prune and sweeps, and the older socket for `metrics show --live` and `metrics reset`. Turning `operator_retention_pass` off makes the engine answer `RunRetentionPass` as disabled-by-flag, so only prune and the sweeps run in `bossctl` as before. Both fallbacks require the explicit disabled-by-flag response.

`devices` sets up the engine's Tailscale listener (`enable-listener`,
`disable-listener`) and pairs, lists and revokes client devices (`pair`,
`list`, `revoke <id>`). Unlike most verbs it is for the operator's own
terminal: the engine refuses worker and coordinator sessions. See the
[setup runbook](../docs/runbooks/ios-tailscale-setup-and-device-install.md).

`agents status <run>` and `agents list` also show the token-experiment arms the engine recorded when the run launched (`agents list` uses the compact form `exp=terse_worker_output:T,delta_rereview:C`, with `T!` for a treatment that was drawn but not applied to the launch). `agents prompt <run>` prints the prompt the run was handed, exactly as persisted at launch, with each experiment's recorded outcome; `--json` carries the same data as structured fields. Nothing is re-drawn at read time, and a run with no recorded arm set says so.

The `agents` family steers individual workers — listing live slots (including
their durable tmux session, token-adoption state, pane-death flag, and last
terminal output time), showing status, printing the exact safe attach command
with `agents attach <execution>`, focusing or stopping a pane, sending user-typed text,
interrupting a turn, launching or reaping an execution, and dumping the
recent transcript (text / raw JSONL / engine-rendered markdown). `probe`
**interrupts the worker's current turn** and delivers the coordinator's
prompt there and then: it sends the driver's own interrupt gesture, waits
for the turn to actually end, writes the text, and reports the settled
delivery state — so the command blocks for a few seconds and exits non-zero
when the text did not land. Interrupting is the default because the reason
to probe a running worker is almost always to redirect it _now_, and the
boundary a waiting probe watches for may be the run's last. `--no-interrupt`
opts back into boundary delivery for a message that genuinely can wait,
since an interrupt aborts whatever the worker was mid-way through.
`--urgent` is queue priority, not a different transport. `work` mirrors `boss`'s
dispatch verbs for symmetry. `dispatch` and `live-status` expose the
internals of the dispatch pipeline for triage when a work item never
reaches a worker pane.

## How it fits

`bossctl` depends on `boss-protocol` for the shared domain types and RPC
shapes, on `boss-client` for the typed engine client, and on
`boss-engine` for engine-side helpers (transcript rendering, state-root
resolution, and the `state.db` schema it reads directly). It is a
top-level binary — nothing else in the monorepo depends on it. Verbs
whose engine-side surface does not yet exist return a structured
`not_implemented` response rather than failing, so the coordinator can
discover which controls are still pending.
