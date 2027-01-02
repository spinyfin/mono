# Boss macOS App (PoC)

SwiftUI frontend for the boss PoC.

## One-command launcher

From repo root:

```bash
export ANTHROPIC_API_KEY=...
tools/boss/scripts/run-macos-poc.sh
```

Engine logs are written to the Boss state root as `engine.log` by default (override with
`BOSS_ENGINE_LOG_PATH`).
Engine PID is written to `engine.pid` in the Boss state root by default
(override with `BOSS_ENGINE_PID_PATH`).
Engine lifecycle events (start, every socket bind, shutdown — clean,
signalled, or panic) are appended as JSON lines to
`~/Library/Application Support/Boss/engine-audit.log` (override with
`BOSS_ENGINE_AUDIT_PATH`). The file lives outside `state.db` so it
survives db wipes; the engine rotates it in-place when it grows past
2 MiB. See [Forensic / audit log](#forensic--audit-log) below.
Internal system status messages are hidden by default. Set
`BOSS_SHOW_SYSTEM_MESSAGES=1` to show them in the chat transcript.

## Default flow (auto-launch engine)

Run the app and let it launch the engine automatically:

```bash
ANTHROPIC_API_KEY=... bazel run //tools/boss/app-macos:Boss
```

By default the app launches:

```bash
BOSS_STATE_ROOT="$HOME/Library"
BOSS_STATE_ROOT="$BOSS_STATE_ROOT/Application Support/Boss"
bazel run //tools/boss/engine/core:engine -- --socket-path "$BOSS_STATE_ROOT/engine.sock"
```

The engine runs from the workspace root.

When auto-start is enabled, the app will:

- reuse a reachable engine discovered through the current or legacy socket,
- compare that engine's fingerprint with the bundled engine even when its PID file is absent,
- otherwise launch a new engine,
- relaunch an engine that exits unexpectedly with bounded exponential backoff,
- keep the engine running when the app exits (unless `BOSS_ENGINE_STOP_ON_EXIT=1`).

## External engine mode

Disable auto-start and point the app to an existing socket:

```bash
ANTHROPIC_API_KEY=... bazel run //tools/boss/engine/core:engine -- --socket-path /tmp/boss-dev-engine.sock
```

```bash
BOSS_ENGINE_AUTOSTART=0 BOSS_SOCKET_PATH=/tmp/boss-dev-engine.sock bazel run //tools/boss/app-macos:Boss
```

## Live coordinator turn-end capture

`scripts/coordinator-chat-live-capture.py` starts a fresh isolated engine and drives the real chat composer binding through `ContentView`, including its nested chat hosting view. It uses the bundled agent host and ACP adapter with the normal Claude login (or `CLAUDE_CODE_OAUTH_TOKEN`). It never launches the installed Boss app. Native chat is enabled only in the temporary engine. The default three messages request harmless prose and one read of the isolated coordinator's instructions; no work items are created.

Build the capture artifacts with Bazel, extract the bundle, and run the driver (replace the absolute checkout and output paths):

```sh
bazel build --remote_download_outputs=toplevel //tools/boss/app-macos:Boss
bazel cquery //tools/boss/app-macos:Boss --output=files
# Use the reported Boss.zip path (the app uses a macOS configuration transition).
ditto -x -k /absolute/checkout/bazel-out/CONFIG/bin/tools/boss/app-macos/Boss.zip /tmp/boss-live-bundle
python3 /absolute/checkout/tools/boss/app-macos/scripts/coordinator-chat-live-capture.py /tmp/boss-live-bundle/Boss.app /tmp/live-chat.png
```

The launcher prints the private log/state directory and shuts down its engine and tmux server when the app exits. `--claude /absolute/path` selects the Claude executable; `--model sonnet` selects the real coordinator model. `--prompts /absolute/messages.json` accepts a nonempty JSON array of messages when investigating another conversation shape. Prompts are sent sequentially after real human turn boundaries. A permission request, backend failure, generation change, missing turn boundary, or reply left below the viewport fails the run rather than being counted as a pass.

The app's opt-in mode is `--capture-reveal-state=coordinator-chat-live --capture-to /tmp/live-chat.png`, with an explicit non-production `BOSS_SOCKET_PATH` and `BOSS_ENGINE_AUTOSTART=0`. Use the launcher to prepare that engine before connecting. It captures a streaming frame when one is observed above 500 bytes, and each settled completed turn, in separate PNGs. The final PNG has a `.json` sidecar containing sequence numbers, activity phases, and actual document/viewport geometry, including frame notifications between samples. Geometry is measured before capture forces layout. Stability means unchanged observed geometry for 500 ms after the turn boundary; it does not mean an arbitrary screenshot delay. Each wait has a 180-second deadline.

The window is never ordered front. This exercises the real engine, login, streaming, composer send action, and view hierarchy, but does not exercise physical keyboard input or visible-window scheduling. No fixture rows or artificial document shrink are inserted. A passing run establishes only what its measurements show; identical before/after captures do not reproduce a regression. Read screenshots back and attach them using the evidence instructions below. Keep private journals and prompts out of public evidence unless reviewed for sensitive content.

## Component screenshot harness (default)

For Boss macOS UI changes, default to the headless component-capture
harness (`//tools/boss/app-macos:component_capture`). It compiles only the
Swift app library and a thin CLI entry point — no `Boss.app` bundle, no
bundled Rust binaries, no Gatekeeper verification, and no engine launch —
and runs headlessly (`NSApplication.ActivationPolicy.prohibited`). Each
entry renders the real SwiftUI view inside a real, never-presented
`NSWindow` via `cacheDisplay` under `NSAppearance.performAsCurrentDrawingAppearance`,
so `NSScrollView` geometry and light/dark semantic colours match the app.

Batch all states for a build into one JSON plan. Omitting `appearance`
renders both `light` and `dark` automatically (inserting `-light` /
`-dark` before `.png`):

```json
{
  "timeoutSeconds": 120,
  "captures": [
    {
      "component": "work-history",
      "state": "populated",
      "output": "/tmp/work-history-populated.png",
      "size": "860x850"
    },
    {
      "component": "work-history",
      "state": "details",
      "output": "/tmp/work-history-details.png"
    },
    {
      "component": "work-history",
      "state": "empty",
      "output": "/tmp/work-history-empty.png"
    },
    {
      "component": "work-history",
      "state": "error",
      "output": "/tmp/work-history-error.png"
    }
  ]
}
```

```bash
bazel run //tools/boss/app-macos:component_capture -- --plan /tmp/capture-plan.json
```

To attach the screenshots too, add `--attach`:

```bash
bazel run //tools/boss/app-macos:component_capture -- --plan /tmp/capture-plan.json --attach --caption-prefix "After"
```

It renders the whole plan, attaches each PNG with `$BOSS_BIN attach --caption`
and prints a `## Screenshots` block to paste into the PR body: the captions and
how they were produced, with no images or links. A caption is
`<prefix>: <component>, <state> state[, <size>] (<appearance>)`; an entry's
`caption` field replaces the part between the prefix and the appearance. There
is no need to open each PNG unless you are checking a specific visual detail.
Add `--dry-run` to render and print the captions and block without attaching.
An identical render (an unchanged state in a before/after pair) is stored once,
and the block says which caption it is under.

Useful commands and plan fields:

- `--list`: print all registered component scenes, default sizes, and
  documented state names.
- Single-shot mode:
  `bazel run //tools/boss/app-macos:component_capture -- --component work-history --state populated --output /tmp/work-history.png --appearance both`
- Entry fields: `component` (required), `output` (required), `state`,
  `appearance` (`light`, `dark`, or `both`; single appearance writes the
  exact `output` path), `appearances` (array of `light`/`dark`), `size`
  (`WxH`), `after` (settle seconds, default `0.15`), `fixture` (optional
  fixture file path), `arguments` (extra string arguments),
  `expandDisclosures` (boolean), `includeWindowChrome` (boolean), `caption`
  (description used by `--attach`).
- Watchdog: 120s by default (`timeoutSeconds` in the plan or `--timeout`).
  A hung render exits non-zero.
- Reference worked example:
  [Sources/ComponentCapture/WorkHistoryComponentScene.swift](Sources/ComponentCapture/WorkHistoryComponentScene.swift)
  (converted from PR #5052). To add a new scene, create
  `Sources/ComponentCapture/<Feature>ComponentScene.swift` and append it to
  `ComponentCaptureRegistry.scenes` in
  [Sources/ComponentCapture/ComponentCaptureScene.swift](Sources/ComponentCapture/ComponentCaptureScene.swift).

## Agent capture (isolated full-app screenshot — exception path)

Use full isolated-app capture (`//tools/boss/app-macos:Boss`) only when a
change concerns app-level layout, window chrome, navigation between
screens, or behaviour that cannot be rendered in isolation (and note why
in the PR body). For component-level changes, use the component harness
above.

The full-app capture path is in-process (`cacheDisplay` on a window that is never
ordered front) — no ScreenCaptureKit, no `screencapture`, no TCC grant,
no window on the operator's screen, no focus theft.

**Signal:** `BOSS_SOCKET_PATH` set to an isolated path outside the Boss state
root and distinct from the legacy `/tmp/boss-engine.sock`. That one env var drives the toolbar
`AGENT CAPTURE — isolated instance` badge, `.accessory` activation
policy (set in `applicationWillFinishLaunching`, never toggled), and a
per-instance `UserDefaults` suite (`dev.spinyfin.bossmacapp.capture`) so
window frames do not bleed into the operator's live app.

**Mode 1 — chrome / layout only (no engine):**

```bash
BOSS_SOCKET_PATH=/tmp/boss-shot-$ID.sock BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- --capture-to /tmp/shot.png
```

The app renders disconnected (`EngineUnreachableBanner` shows; board empty),
writes the PNG, and exits. Optional `--capture-after <seconds>` delays the
grab (default ~0.6s) so SwiftUI can finish first layout.

**Mode 2 — realistic UI with fixture state:** start an isolated engine first
(already permitted by the launch guard), seed a **fixture** DB (never copy
the operator's `state.db`), then capture:

```bash
env -u BOSS_EVENTS_SOCKET BOSS_WORKER_POOL_SIZE=0 \
  bazel run //tools/boss/engine/core:engine -- --socket-path /tmp/boss-shot-$ID.sock
# seed fixture rows via the boss CLI against that socket, then:
BOSS_SOCKET_PATH=/tmp/boss-shot-$ID.sock BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- --capture-to /tmp/shot.png --capture-after 3
```

Optional `--capture-appearance=light|dark` pins `NSApp` appearance before
the grab. Optional `--capture-size=WxH` sets the content size so trailing
toolbar items (Paused pill, notification bell) stay out of the overflow
chevron at the default 1060-wide capture window.

**Batch variants into one launch.** Every `bazel run … -- --capture-…`
extracts a fresh ad-hoc-signed app, so macOS shows a "Verifying 'Boss'…"
Gatekeeper prompt per launch. Gather every state, appearance, size, and
fixture input into one JSON plan — including before/after pairs whose binary
is unchanged — and launch once per build:

```json
{
  "timeoutSeconds": 180,
  "captures": [
    {
      "output": "/tmp/brief-light.png",
      "revealState": "revision-brief",
      "appearance": "light",
      "briefMarkdown": "/tmp/brief.md"
    },
    {
      "output": "/tmp/brief-dark.png",
      "revealState": "revision-brief",
      "appearance": "dark",
      "briefMarkdown": "/tmp/brief.md"
    },
    {
      "output": "/tmp/review.png",
      "revealState": "merge-popover",
      "size": "1400x900",
      "cardJson": "/tmp/cards.json"
    }
  ]
}
```

```bash
BOSS_SOCKET_PATH=/tmp/boss-shot-$ID.sock BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- --capture-plan /tmp/captures.json
```

The app runs each entry sequentially in-process and exits after the last
one. Entry fields: `output` (required), `revealState`, `appearance`,
`size`, `after`, `briefMarkdown`, `cardJson`, `reviewFooter`,
`attachmentImage`, `mergeStatusFile`, and `arguments` for the remaining
fixture flags. Single-capture flags still work and run as a one-entry
plan; do not loop them for variants. The app selects its shared model from
all plan entries, including a family that appears after ordinary fixtures.
`coordinator-chat-live`, `tooltip-churn`, `--capture-metrics`, and
`--capture-token-usage` each require their own shared model; variants of one
family can share a plan, but combining different families from this list
is rejected. Use a separate plan for each of those families.

Every capture run has an overall watchdog: 300s by default, overridden by
the plan's `timeoutSeconds` or `--capture-timeout <seconds>`. A hung run
exits non-zero with a message rather than staying alive for hours.

**Launch-guard contract:** `bazel run` of an `app-macos` target is allowed
only when both `BOSS_SOCKET_PATH` is non-production and
`BOSS_ENGINE_AUTOSTART=0`. Direct `/Applications/Boss.app`, `open -a Boss`,
and bare binary launches remain blocked. The hard gate in
`agent_launch_guard.rs` is unchanged.

**Screenshot viewer capture:** add `--capture-reveal-state=attachment-viewer
--capture-attachments=2 --capture-attachment-image=<png>` to a `--capture-to`
run to render the real screenshot viewer with a fixture image; add
`--capture-viewer-resize` to capture it again after a live window resize and
sidebar collapse.

**Known capture limits (measured on macOS 26):**

- `NavigationSplitView` sidebar with `.listStyle(.sidebar)` loses **row text**
  under `cacheDisplay` (solid flat background). Detail pane, toolbar badge,
  and chrome survive. Sidebar layout bugs need a different verification path.
- Glass toolbar controls (FB20272917) may blank; the capture badge is a custom
  capsule so it stays legible.
- Agents-mode libghostty surfaces stay mounted at opacity 0 in Work mode;
  opacity-0 Metal layers do not blank the rest of the capture (measured).
- A **bare offscreen `NSHostingView`** (one never installed in an `NSWindow`)
  does not give its scroll views real scroll geometry: the nested scroll
  view's document view stays zero-width, and SwiftUI's
  `.onScrollGeometryChange` never fires, so any view that sizes itself from a
  scroll container's width lays out differently than it does in the app.
  Markdown tables are the case that bit us — see
  `MarkdownTableOverflowTests`, which hosts every case in a real `NSWindow`
  for exactly this reason. **Do not screenshot layout through a hand-rolled
  offscreen `NSHostingView`**; use `//tools/boss/app-macos:component_capture`
  (which hosts every scene in a real non-presented `NSWindow`) by default,
  or full isolated-app capture when app-level chrome/navigation is needed,
  and if a capture fails say so rather than substituting a bare offscreen
  render.

Do not commit capture PNGs to the branch. Open an image only when checking a
specific visual detail, and state in the PR body what you verified and what you
could not.

### Capturing a screenshot for your own verification

Do not commit capture PNGs — and do not delete them either. Attach them:

```sh
boss attach /tmp/shot.png --caption "toolbar badge, after the fix"
```

The engine copies the bytes into a content-addressed store under its state
root — outside the cube workspace, which is released and recycled — and prints
a loopback gallery URL (`http://127.0.0.1:8419/w/<work-item-id>`). That gallery
is only reachable on the machine that captured the screenshot, so its URL (or
any other localhost link) must not go in a PR body. To put the same capture
in a GitHub PR body, upload the PNG to GitHub's user-attachments endpoint
(`POST https://uploads.github.com/user-attachments/assets`) and embed the
returned `https://github.com/user-attachments/assets/...` URL. Do not commit
the PNG. Use `boss attach --list` to inspect what a work item already has
locally.

Retention is bounded (90 days, with a 1 GiB backstop; see
`BOSS_ATTACHMENT_RETENTION_DAYS`) and a reclaimed link explains itself rather
than 404ing. `bossctl attachments list` shows what is stored;
`bossctl attachments sweep` reclaims on demand. Set `BOSS_ATTACHMENT_PORT=0` to
disable the surface — attachments are still stored, but no link is minted.

## Overrides

- `BOSS_SOCKET_PATH`: unix socket path (default `engine.sock` in the Boss state root)
- `BOSS_ENGINE_AUTOSTART`: set `0` to disable app-managed engine launch
- `BOSS_ENGINE_CMD`: custom command used when auto-start is enabled
- `BOSS_ENGINE_PID_PATH`: engine pid file path (default `engine.pid` in the Boss state root)
- `BOSS_ENGINE_FORCE_RESTART`: set `1` to force-restart the engine on app launch
- `BOSS_ENGINE_STOP_ON_EXIT`: set `1` to stop engine when app exits
- `BOSS_ENGINE_RESTART_BACKOFF_SECONDS`: comma-separated restart delays in seconds (default `1,2,4,8,16,30`)
- `BOSS_ENGINE_RESTART_MAX_ATTEMPTS`: maximum automatic restart attempts before the app shows a manual-restart banner (default `6`)
- `BOSS_SHOW_SYSTEM_MESSAGES`: set `1` to include internal system status messages
- `BOSS_ENGINE_LOG_PATH`: log file path (default `engine.log` in the Boss state root)
- `BOSS_ENGINE_LOG_MAX_BYTES`: rotate the text log before a record would exceed this size (default `104857600`, 100 MiB)
- `BOSS_ENGINE_LOG_MAX_FILES`: number of rotated text-log backups to retain (default `20`)
- `BOSS_ENGINE_AUDIT_PATH`: audit log file path (default
  `~/Library/Application Support/Boss/engine-audit.log`)
- `RUST_LOG`: tracing filter for engine logs (default `info`)

## Idle CPU regression guard

`bazel test //tools/boss/app-macos:AppIdleTests` hosts the real `ContentView` with 500 tasks, 50 local workers, and a long coordinator conversation. It exercises kanban, navigator, agents, and coordinator views while quiet, receiving unchanged events, and receiving changing events. An independent producer offers worker snapshots, task updates, and chat state through the production main-thread event drain. It replays decoded events; it does not start an engine or worker, or measure socket decoding.

The test measures main-thread Mach CPU time, run-loop awake time, actual hosting-view layouts, and presentation counters. It also checks individual event costs and composer input-to-layout latency under traffic. Coordinator typing emits one greppable `APPIDLE_TYPING_SAMPLE` line with every input latency, p95, max, main-thread CPU and wall time, replayed-event count, host, processor count, load average, and aligned per-input schedule and insert-and-layout wall/CPU series. Input latency and schedule wall time start after the replayed batch is emitted, as the input is queued on the main thread. Schedule CPU starts earlier, before emission, so main-thread replay work that runs during emission is counted and schedule CPU can exceed schedule wall time. Work wall and CPU cover insertion and layout. The aligned `insert_ms` and `layout_ms` series split each key’s work into insertion and layout. Missing CPU reads are `-1`, excluded from CPU percentiles. The line also splits each key's latency into `run_ms` (main-thread CPU, queued plus own) and `off_cpu_ms` (the rest), with their p95 and max, and records `main_priority_min`, the lowest main-thread priority seen after a key (97 is the real-time band). A failed typing assertion repeats the whole line. Keys still inside either phase after 100 ms are sampled off the main thread every 250 ms, up to three captures per key. Each capture emits `APPIDLE_TYPING_STALL` with zero-based `key`, `phase`, `sample`, phase `elapsed_ms`, phase `main_cpu_ms`, Mach `run_state` (1 running/runnable, 2 stopped, 3 waiting, 4 uninterruptible, 5 halted; -1 unavailable), and symbolicated `frames` separated by `|`. Run state is queried before the stack walker suspends the thread. Captures racing a phase transition are discarded; fast keys never capture. Failed typing assertions repeat the stall lines. This uses `MainThreadBacktrace`, with a per-key watchdog rather than the app monitor’s heartbeat and idle-stack filter; a wait in system services is relevant here. All acceptance budgets and their rationale live in `Tests/EngineIntegration/AppIdleTests.swift`. The macOS CI target wildcard includes this test. Body counters alone are insufficient: a repeating rendering effect can consume a core without evaluating a view body.

### Typing latency on a busy host

The 50 ms p95 and 250 ms max are wall-clock limits, so a main thread that is ready to run but has no processor would count against them. macOS has no per-thread measure of that wait that an unprivileged test can read: the kernel keeps a per-thread runnable timer, but only `stackshot` and kperf (root) return it, `thread_info` and `proc_pidinfo` omit it, and `proc_pid_rusage` reports it for the whole process. So nothing is subtracted and neither limit moves. Instead the test removes the wait: while typing is timed, the main thread runs under `THREAD_TIME_CONSTRAINT_POLICY`, macOS's unprivileged real-time band (`Tests/EngineIntegration/AppIdleRealTimeThread.swift`). Running, blocking, I/O and sleeping take as long as before and still count. This also stops the app's own other threads from delaying the main thread by competing for processors; a main thread that blocks on one of them is still counted. The test fails if the policy cannot be set. Nothing outside the test changes, and no worker configuration is involved.

With `main_priority_min=97`, `off_cpu_ms` is close to the time the main thread was blocked. Without it, `off_cpu_ms` is blocked time and processor wait combined, and they cannot be told apart.

`AppIdleTypingGuardTests`, in the same target, keeps this honest with 1.5 s typing samples: a spinning thread on every processor must not fail the budget; 70 ms of extra main-thread CPU per key, and one key blocked for 400 ms while using little CPU, must each exceed it, both on a quiet host and under those spinning threads.

The target also charges eight scheduler slots (`cpu_count` remotely, `cpu:8` locally), which reduces but does not prevent neighbouring work.

Opt-in reproduction inputs, used with `--test_filter=AppIdleTests/testCoordinatorBecomesIdle`; CI sets none of them:

- `--test_env=BOSS_IDLE_REALTIME=0` measures without the real-time policy (also honoured by the guard tests, whose contention case then fails).
- `--test_env=BOSS_IDLE_CPU_HOGS=<n>` spins `<n>` user-interactive threads inside the test process.
- `--test_env=BOSS_IDLE_LOAD_PROCESSES=<n>` spins `<n>` separate processes at default priority, which end with the measurement (or after 60 s if the test dies).
- `--test_env=BOSS_IDLE_FORCE_QUEUED=1` queues each key behind a replayed batch and that batch's layout, so schedule wall time is the wait behind both.

The load inputs take processors from everything else on the host, including other builds on a shared worker; run them briefly and one at a time.

`bazel test //tools/boss/app-macos:AppIdleTypingWatchdogTests` verifies the watchdog separately: injected key operations hold the main thread in a semaphore wait until three samples arrive, and the records must name that blocking function in both insert and layout phases. Fast operations followed by idle time must produce no captures. Keeping this in its own process avoids warming the composer before the latency-budget test.

Each surface and event prints one line starting with `APPIDLE_CPU_SAMPLE`: every sample's main-thread `cpu_ms`, wall and awake time, the test process's CPU time, performance-core CPU time, instructions and cycles, and the host, processor count, thermal state and load average. The budget applies to `cpu_ms` only, which excludes other threads and processes but still grows on an efficiency or down-clocked core. When a budget fails, compare `process_minstructions` with a passing run: unchanged instructions with higher CPU time point at the host, more instructions point at the app.

A failed count names its metric and lists every nonzero work counter of that window. A `navigator_modelPublish` in a worker or chat-state window, or in the quiet phase, is a model publish that no engine event caused: periodic app work that landed in the window. Each publish rebuilds the navigator chrome and lays the window out once, so a five-second poll that rewrote an unchanged `@Published` list pushed a worker update from three layouts to four whenever a tick fell in its window. The quiet phase therefore allows no model publish at all, and `testAnUnchangedCriticalPriorityPollAddsNoWorkToAWorkerUpdate` places a poll tick inside a worker-update window on purpose.

For a real-app Instruments trace, build `//tools/boss/app-macos:Boss` with `--remote_download_outputs=toplevel`, extract its `Boss.zip` into a temporary directory, then run `scripts/idle-profile.py` with the extracted bundle's absolute path and an absolute output prefix. The script directly executes that exact binary and attaches Instruments to its PID; do not use `xctrace --launch`, which can resolve the bundle identity to an installed copy. No production engine or defaults are used.

One app launch covers every surface and produces a `.trace`, per-phase counters in `.json`, a `.log`, and screenshots suffixed with the surface name. The trace includes Time Profiler and public `PointsOfInterest` phase intervals, with SwiftUI layout tracing requested. Check Instruments' warnings: an empty SwiftUI instrument is not evidence. Correlate the phase intervals with the Time Profiler stacks and `UIUpdateCounters`, `NavigatorWorkCounters`, and stall-monitor results. Keep the same fixture, workload, instrumentation, and budgets when comparing before and after. Register screenshots with the review artifact tooling; do not commit trace bundles or images.

## Forensic / audit log

Every engine process appends one JSON line per lifecycle transition to
`~/Library/Application Support/Boss/engine-audit.log`:

- **`start`** — written before any work runs. Carries `pid`, `ppid`,
  `argv`, `parent_command` (best-effort `ps -o command=` of the
  parent), `launched_by` (`app` if `BOSS_APP_PID` is set, else
  `standalone`), `app_pid` (the value of `BOSS_APP_PID` when set),
  `exe_path` (`std::env::current_exe()`), `engine_version` (stamped
  Boss version; `unknown` if unstamped, never `0.0.0`), `git_sha`,
  `git_dirty`, `socket_paths` (the frontend and events sockets the
  engine _intends_ to bind), `state_db_path`, and `prior_state_db_size`.
  `parent_command` is often `/sbin/launchd` because the app detaches
  the engine with `nohup`; `launched_by` / `app_pid` are the
  launcher, not the reparented ppid.
- **`instance_lock_failed`** — this process lost the pid-file
  exclusive flock to a live engine. Carries `holder_pid`,
  `lock_path`, `launched_by`, `app_pid`, `exe_path`. The matching
  `shutdown` reason is `error:instance lock held by pid <holder>`.
- **`socket_bound` / `socket_bind_failed`** — emitted at each
  `UnixListener::bind` site. `socket_kind` is `frontend` or `events`.
  Failures include the formatted error.
- **`shutdown`** — written when a graceful-shutdown signal fires
  (`reason="signal:SIGINT"` / `signal:SIGTERM`), when `app::run`
  returns an error (`reason="error:<first line>"`), or when the
  process panics (`reason="crash:<first line>"`). Carries
  `uptime_sec` derived from the start record. A `start` line with no
  matching `shutdown` is itself the signal that the prior instance
  died unrecoverably (e.g. `SIGKILL`).

The file is bounded at ~2 MiB; on overflow the engine drops the
oldest half on the next append. Inspect it with `tail` or
`jq -c . engine-audit.log | tail`. To override the path (tests,
out-of-tree installs) export `BOSS_ENGINE_AUDIT_PATH`.

## Agents mode (Phase 6a libghostty embedding)

The toolbar's **Agents** mode is a full-bleed 4 × 2 grid of `libghostty`
terminal panes (one per worker slot). Each pane runs `claude` directly
via libghostty `initial_input` — engine-driven spawn lands in Phase 6f.

The Boss pane is intentionally not here; per the V2 design it lives in
**Work** mode as a docked panel (Phase 7). Phase 6a ships only the
worker grid.

### Bootstrap

`GhosttyKit.xcframework` is **not** checked in. Build it locally first:

```bash
cd tools/boss/app-macos
./scripts/bootstrap-ghosttykit.sh
```

The script clones `ghostty-org/ghostty`, builds the macOS xcframework via
zig, and places it at `tools/boss/app-macos/ThirdParty/GhosttyKit.xcframework`.

Requirements: macOS 15+, Xcode Metal Toolchain (`xcodebuild
-downloadComponent MetalToolchain`), and `zig@0.16` (Homebrew preferred,
falls back to a cached download).

### Run

Agents-mode panes are currently SwiftPM-only:

```bash
cd tools/boss/app-macos
swift run Boss
```

The Bazel build does not include `Sources/Ghostty/*.swift`; under Bazel
the Agents tab shows a placeholder pointing at this section. The Work
tab is unaffected and continues to function in both build paths.

### Known limitation: claude folder-trust prompt

Each pane launches `claude` in `$HOME` with no leased workspace yet, so
on first run claude shows its interactive workspace-trust prompt
("Accept" / "Cancel"). Click Accept once per pane the first time; the
acceptance is persisted in `~/.claude.json` and won't repeat on
subsequent app launches. This goes away in Phase 6f, where each worker
runs in a leased cube workspace the user already trusts.

### Native pull request diffs

Bazel builds always use the standalone `lib/swift/diff-viewer` library in both
the navigator Diff tab and the PR diff window. `swift run Boss` uses the
legacy renderer because its package does not link the Bazel library.

The Unified / Side by side control remembers its choice across surfaces and
app launches using the isolation-aware `prDiff.layout` preference. File lists,
refresh, revision headers, and missing-patch explanations remain shared.

The `pr-diff` component capture scene covers files, single, empty, error,
loading, omitted, oversized, and computed states. Its arguments accept `--tab`
and `--side-by-side`. For the full isolated app, the existing
`pr-diff-tab` and `pr-diff-window` capture states accept
`--capture-diff-side-by-side`.
`--capture-diff-scroll-check` briefly presents the isolated capture window,
sends a two-axis wheel event to the real native scroll view, and fails unless
both axes move. Supply `--capture-diff-json=<path>` with a patch tall and wide
enough to scroll. This opt-in check requires `BOSS_SOCKET_PATH` pointing to a
temporary socket and `BOSS_ENGINE_AUTOSTART=0`; it never needs the live engine.
