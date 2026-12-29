# Coordinator attachment blocked by startup history import

On app registration, `sessions::attach_coordinator_to_registered_app` acquires
the coordinator lifecycle mutex before validating the surviving tmux session.
Previously, `spawn_startup_history_import` held that same mutex for its entire
background import: chat journals, Claude transcripts, Codex rollouts, redaction,
product attribution, media copying, and WorkDb persistence. Fast engine startup
and successful worker adoption therefore did not imply that the coordinator
could attach. Its attach task could still be waiting for all historical input.

The app sends registration as soon as the engine connects. `BossPaneModel` does
not create its Ghostty viewer until it receives `AttachCoordinatorPane`.
`BossPaneTerminalView` renders black while that session is absent. Consequently,
time spent waiting for history was time with no terminal surface at all; tmux
attach, resize, and rendering had not started. The reported heavy reads from
`persist_coordinator_history_session` belong to this import, not to the small
metadata lookup in `coordinator_tmux_record`.

The barrier now protects retention instead of launch or adoption. Existing
terminal and chat sessions can be adopted while import proceeds, and creating
a new chat generation proceeds immediately while retention waits so it cannot
delete unarchived journals. Turning off
`coordinator_launch_ahead_of_history_import` restores the wait on generation
creation.
The background live archive writer also waits before draining its coalesced
snapshot, so a stale startup import cannot overwrite newer live messages.
Topic forwarding does not wait for that writer. Adoption can proceed when the
existing chat forwarder remains active or no previous archive worker exists.
Replacing or clearing a chat service drains its previous archive worker while
holding the lifecycle mutex, so a finished forwarder, backend switch, or reset
during import can still delay attachment until import completes. This preserves
final-snapshot ordering; the switch does not remove that dependency.
The lock order is lifecycle then history when both are needed; concurrent import
takes only history. `coordinator_attach_during_history_import` defaults on.
Disabling it restores the lifecycle barrier for subsequent startup imports and
makes subsequent viewer requests wait for an import already in progress.

No placeholder, timeout, or timed redraw is part of the fix. Remaining startup
work includes the tmux identity/liveness checks and the existing bounded version
probe. The new timing logs distinguish those costs from archival.

## Reproduction and evidence

Build the app with Bazel and extract its `Boss.zip` to a temporary directory.
Run `tools/boss/app-macos/scripts/coordinator-startup-capture.py` with the absolute
path to that extracted `Boss.app` and an output directory. The script uses two
private engine sockets and databases, creates idle tmux terminal fixtures, then
restarts the engines with those sessions still alive. It never launches the
installed app or uses a model account. Both captures use the real registration,
session adoption, `ContentView`, and Ghostty viewer code in one quiet app launch.

A FIFO in a fixture generation holds its journal read open until capture ends.
This is deliberate storage-delay injection, not a claim that production used a
FIFO. With the switch off, the capture checks that no terminal surface exists
after 65 seconds. With it on, capture waits for the fixture's pre-existing text
in the actual Ghostty viewport while history is still held. The PNG sidecars
record registration and viewport-observation durations. The two screenshots
must be registered with `boss attach`; they are not committed.

In the December 15 isolated run, the old ordering still had no terminal surface
66.6 seconds after registration was acknowledged. With concurrent attachment,
the engine attachment path took 110 ms: tmux resolution 21 ms, session adoption
79 ms, and the viewer request 8 ms (individual steps are rounded down).
Metadata lookup was under 1 ms. Ghostty surface creation took 18 ms, and the
fixture text reached the viewport 191 ms after registration was sent. History
remained blocked throughout, finishing only when the fixture released its FIFO
after both captures, at 68.4 seconds in the fixed engine.

The fixed PNG was captured 1.015 seconds after its fixture started, including
an explicit 600 ms capture-only settling interval after viewport observation.
Inspection confirmed the restored conversation was drawn, whereas the old
ordering's image was black. The settling interval does not alter production
startup or trigger a redraw; it prevents the screenshot from racing Ghostty's
asynchronous renderer. The isolated fixture has no model credentials, so its
API-key warning is expected.

The original incident has no attachment-phase timing, so its precise historical
duration cannot be reconstructed from the supplied engine-startup lines. The
controlled reproduction establishes the unbounded dependency and verifies its
removal without attributing all host load to a particular database statement.

## Reading the timings

Engine timing lines include `phase`, `step`, `step_ms`, and
`since_phase_start_ms`. The one-shot import uses info-level `startup timing`.
Recurring attachment, lookup, adoption, viewer requests, and generation creation
use debug-level `coordinator lifecycle timing`; enable debug logging to inspect
those phases. Relevant phases are:

- `coordinator_history_import` and `coordinator_history_sources`: whole import
  and chat/Claude/Codex source phases.
- `coordinator_launch`: engine start through the first coordinator of the
  process, reporting `engine_start_to_launch` or `engine_start_to_adopt`.
- `coordinator_attach`: lifecycle-lock wait, tmux resolution, session recovery,
  chat service installation, and viewer attachment.
- `coordinator_session_lookup` and `coordinator_session_adoption`: metadata,
  session existence, token/options, pane liveness, identity, version baseline,
  and instruction-change nudge.
- `coordinator_viewer_request`: history rollback barrier, pane PID, version
  probes, and the app RPC.
- `coordinator_generation_creation`: immediate `create` when launching ahead
  of a held import (retention is deferred until the barrier frees), or
  `history_import_wait` followed by `create_and_prune` when the barrier is free
  or `coordinator_launch_ahead_of_history_import` is off.

App unified logs in category `coordinator-startup` record registration sent,
attach received, viewer installed, surface creation, first geometry, and
the first visible surface per viewer. Only capture runs emit
`viewport_output_observed`, after the expected fixture text reaches the viewport.
Viewport observation is not a GPU presentation callback; inspect the attached
image to verify pixels. The probe only reads content and never forces a redraw.

Regression tests exercise a real Unix-stream registration with the history
barrier held, both switch settings, and preservation of an expired journal
before concurrent generation creation can prune it. They also verify that the
latest live archive snapshot wins after startup import finishes.
