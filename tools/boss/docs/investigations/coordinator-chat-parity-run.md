# Coordinator chat parity evidence and operator runbook

**Follow-up, 2026-12-12 UTC:** the [live turn-end comparison](coordinator-chat-turn-end-live.md) adds a scripted isolated-app driver and reports thirty real turns plus six registered comparison screenshots. The persistent hidden-reply symptom did not reproduce on either observer version. The report below remains the historical eleven-item parity assessment.

- **Date:** 2026-12-03
- **Status:** Acceptance incomplete; keep the terminal backend as the default.
- **Source baseline:** `13d5b090e1275a68403774f3f3e79831384164ec` (`main`, bundled adapter).
- **Related design:** [Native SwiftUI coordinator chat panel][design].
- **Earlier evidence:** [ACP spike][spike] ([mono#3922](https://github.com/spinyfin/mono/pull/3922)); [bundled adapter, mono#4154](https://github.com/spinyfin/mono/pull/4154).

The native coordinator implementation is present, but the eleven-item acceptance gate has not been demonstrated through an isolated, scripted app. This report separates source findings, component evidence, and earlier live observations, and consolidates the operating instructions and fallback procedure.

## Verdict

**Do not flip `coordinator_native_chat` on by default on this evidence.** No item below has a complete observation through the required app → isolated engine → real agent host → real adapter → authenticated Claude path. A successful component test or prepared screenshot is supporting evidence, not a substitute for that path.

The [current capture implementation][capture] calls `loadFixture` / `loadSendFixture`; its permission cards, streaming text, and errors are prepared data. [Capture dispatch][capture-dispatch] routes to a standalone `CoordinatorChatModel` without engine bindings. There is no scripted conversation driver in these chat capture modes. Adding one is the first follow-up; it is not part of this document-only change.

## Method and evidence boundaries

The source review follows the [operational documentation index](../operational-docs.md), the design's eleven parity entries, the lifecycle and service implementations, and the app's bindings. Paths below are relative to `tools/boss/` unless specified otherwise.

Evidence classes used throughout:

- **Current observation:** a command or capture performed for this report, with its result recorded below.
- **Earlier observation:** an explicitly attributed result in the ACP spike; not rerun merely by citing it.
- **Source finding:** behavior established by reading code; no claim that it happened in a live acceptance session.
- **Open:** the required observation is missing. This does not by itself establish a product defect.

Environment checks found installed Claude Code **2.1.335**, Node on PATH, no `claude-agent-acp` command on PATH, and no `CLAUDE_CODE_OAUTH_TOKEN` environment variable. No credential value was read or printed. The missing token means the credential-isolated Bazel live tests are not ready to run as documented; it does not establish that the user's ordinary Claude login is absent.

The [live engine test][live-test] and [handoff live test][handoff-live-test] register a Rust RPC client as the app. Their [tool repository][live-tools] expects an npm adapter layout. They neither drive the SwiftUI composer nor provide the scripted-app captures required for final acceptance. The bundled standalone adapter is a different provisioning path.

## Current observations

### Build and hermetic checks

The following build exited **0** and produced the app, manual probe, real host and bundled adapter. `toplevel` was used because these artifacts were needed on disk.

```sh
bazel build --remote_download_outputs=toplevel \
  //tools/boss/app-macos:Boss \
  //tools/boss/engine/coordinator-chat:live_adapter_probe \
  //tools/boss/agent-host:boss-agent-host \
  //tools/boss/claude-agent-acp:adapter
```

The following test command exited **0**. Bazel reported **five cached passes, zero tests newly executed**; this is component evidence from the normal cache, not five live acceptance sessions.

```sh
bazel test \
  //tools/boss/agent-host:agent_host_test \
  //tools/boss/agent-host:relay_test \
  //tools/boss/engine/coordinator-chat:coordinator-chat_test \
  //tools/boss/engine/coordinator-chat:service_test \
  //tools/boss/claude-agent-acp:adapter_test
```

The host/service tests use scripted peers. The adapter smoke test checks its version, installed-CLI override and ACP initialization with a harmless stand-in; it does not use a real login.

### Real adapter and login: service recovery only

One invocation of the existing [manual probe][probe] exited **0**, reporting `LIVE_PROBE: all scenarios passed`. It used the bundled adapter **0.110.0** (also checked directly with `--version`), installed Claude **2.1.335**, the normal login, model `haiku`, and permission mode `default`. The probe unsets `ANTHROPIC_API_KEY`; no credentials were supplied on its command line.

With `REPO` naming the absolute checkout and `CLAUDE` the installed executable, the invocation was:

```sh
env -u BOSS_EVENTS_SOCKET \
  "$REPO/bazel-bin/tools/boss/engine/coordinator-chat/live_adapter_probe" \
  --host "$REPO/bazel-bin/tools/boss/agent-host/boss-agent-host" \
  --adapter "$REPO/bazel-bin/tools/boss/claude-agent-acp/claude-agent-acp" \
  --claude "$CLAUDE"
```

This is a manual `rust_binary`, not a test binary run outside Bazel's test sandbox. It creates its own session under `/tmp/bcl-<pid>/session`, outside Claude's temporary root, and launches the real host directly. **It does not start an engine, a tmux coordinator, or an app.** Its output calls scenario 1 an “engine restart,” but the source recreates `ChatService` in the same process. That narrower interpretation governs this report.

Observed in that single session:

1. The first turn was still in flight when the service was recreated, with a second message queued. The recovered service produced exactly `first`, then `second`, for the corresponding prompts and returned to idle.
2. A later `touch live-probe-marker.txt` request produced permission request ID `0`. Service recreation recovered it; answering `allow-once` caused the command to run, and the probe verified the marker file existed.

Excerpt from the probe's **journal summary**, preserving its sequence numbers and directions (these are summaries of journal records, not raw JSON lines):

```text
LIVE_PROBE: journal   15 ToAgent request 5 "session/prompt"
LIVE_PROBE: journal   23 FromAgent response 5
LIVE_PROBE: journal   24 ToAgent request 6 "session/prompt"
LIVE_PROBE: journal   28 FromAgent response 6
LIVE_PROBE: journal   29 ToAgent request 7 "session/prompt"
LIVE_PROBE: journal   34 FromAgent request 0 "session/request_permission"
LIVE_PROBE: journal   36 ToAgent response 0
LIVE_PROBE: journal   50 FromAgent response 7
LIVE_PROBE: all scenarios passed
```

The probe removes its private generation files on exit. Its printed summary and outcome were retained; no raw wire/intent artifact or matching live UI capture is available from it. This result supports item 9's service-recovery mechanism and permission-ID handling, not auto-mode denial, app/engine restart acceptance, concurrent takeover or a complete version-skew matrix.

### Quiet fixture captures

Three isolated `bazel run` captures exited **0**, produced PNGs, were read back, and were registered by the captions below. Each used `BOSS_ENGINE_AUTOSTART=0`, a distinct `BOSS_SOCKET_PATH` under `/tmp/boss-chat-parity.MQYXwA/`, and an unset `BOSS_EVENTS_SOCKET`. No real engine was started for these captures. macOS printed a sandbox-extension diagnostic during launch, but the PNGs were produced and inspected successfully.

Representative command (the other two replace the state and output filename):

```sh
env -u BOSS_EVENTS_SOCKET \
  BOSS_SOCKET_PATH=/tmp/boss-chat-parity.MQYXwA/conversation.sock \
  BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- \
  --capture-reveal-state=coordinator-chat \
  --capture-to /tmp/boss-chat-parity.MQYXwA/conversation.png
```

| Registered caption                                                   | Capture state and size                  | What was visually verified                                                                                                                                                                                                             |
| -------------------------------------------------------------------- | --------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Coordinator chat fixture: conversation, queue status and image chips | `coordinator-chat`; 840 × 2104          | Conversation rows, code block, completed tool row, sent thumbnail, working/queued status, draft image chips and inline unsupported-format message. The compaction chip is elided at this width; no full compaction detail was checked. |
| Coordinator chat fixture: tool results and permission states         | `coordinator-chat-activity`; 840 × 4064 | Expanded input/output, pending/running/completed/failed/not-run tool statuses, truncation indication, and pending/sending/failed/answered/rejected/withdrawn/cancelled permission states. No buttons were exercised against an engine. |
| Coordinator chat fixture: failure card and terminal fallback action  | `coordinator-chat-failed`; 840 × 904    | Inline failure reason, terminal-fallback button and stopped status. The fixture's login/install wording is prepared text, not an observed authentication failure.                                                                      |

These are off-screen renders, not clipboard or on-screen-window acceptance. Their registered copies are available with the local run evidence; no machine-local attachment URL is published here.

## Eleven-item acceptance ledger

Every row remains **open for full-path acceptance**. The last column identifies the design entry responsible for the next observation, not a newly inferred defect in that entry.

| Item | Required behavior                                                                              | Evidence available                                                                                                                                                                                                                                                                  | Missing observation and named entry                                                                                                                                                                                                                                                                                |
| ---- | ---------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 1    | A typed message streams an answer; tool calls and results are visible.                         | The [service tests][service-tests] exercise streaming and tools against a scripted child. The capture renders prepared conversation/tool rows. Earlier spike S1/S4 observed the real adapter.                                                                                       | Drive the real composer and capture a growing answer, tool start, and tool result. **Chat panel: conversation rendering; composer, send, queue and stop; tool activity and permission requests.**                                                                                                                  |
| 2    | Coordinator instructions, allow rules and memory work; `boss` and `bossctl` do not prompt.     | [Lifecycle setup][lifecycle] loads user/project/local settings and uses the coordinator directory; earlier spike S2 observed instructions and allow rules outside Claude's temporary root.                                                                                          | Use the actual app-rendered instructions, confirm a harmless rule and memory fact, and run read-only `boss` / `bossctl` commands against the isolated engine. **Coordinator lifecycle on the chat backend.**                                                                                                       |
| 3    | Auto mode is selected and permission requests can be answered from the panel.                  | Lifecycle selects `auto` and rejects an offered `bypassPermissions` mode; captured fixture cards cover answer states. The current probe answered a real recovered request in `default` mode. Earlier spike S3 did not produce a real auto-classifier denial.                        | Observe an actual classifier denial in auto mode, answer a real pending request from the panel, and correlate its request ID with the wire reply and tool result. **Coordinator lifecycle; Chat panel: tool activity and permission requests.**                                                                    |
| 4    | Stop interrupts a turn; the next message works.                                                | Service tests cover permission cancellation, turn cancellation, and returning queued operator messages. Earlier spike S5 observed adapter cancellation.                                                                                                                             | Press Stop through the real panel during a turn; capture the stopped state, returned draft, and successful next reply. **Chat panel: composer, send, queue and stop.**                                                                                                                                             |
| 5    | Background completion arrives without a prompt and its result survives.                        | Lifecycle requires `backgroundSubagents` and `asyncTasks`; reducer fixtures cover autonomous turns. Earlier spike S6 observed real background completion with those capabilities.                                                                                                   | Run a background agent on the full path, send no intervening prompt, and capture its completion plus its autonomous turn boundaries. **Engine chat service; Coordinator lifecycle.**                                                                                                                               |
| 6    | The model sees a pasted screenshot.                                                            | Service tests cover image-only messages and replay after source removal. Earlier spike S7 supplied an image programmatically; capture chips are fixtures.                                                                                                                           | **Repo owner:** paste a screenshot with the real keyboard gesture in an on-screen isolated app, then verify the model describes its contents. Scripted attachment delivery and thumbnail replay also need recording. **Chat panel: image attachments.**                                                            |
| 7    | A fresh session receives the start brief and states one of the five handoff states.            | The lifecycle queues the private initial prompt; [handoff documentation][handoff] names the five states. A fresh-session live test exists but is not an app capture.                                                                                                                | Capture a new generation's first reply and join its initial intent to the wire prompt; record which state was stated. **Handoff and engine prompts on the chat backend.**                                                                                                                                          |
| 8    | Reset writes/carries a handoff; forced reset and authorization redelivery work.                | The dedicated live test covers a normal reset with a real handoff, when its prerequisites are provided. Source distinguishes forced reset and tracked authorization delivery.                                                                                                       | Run all three variants through the app. Record saved handoff state and continuity without exposing the write credential. **Handoff and engine prompts on the chat backend.**                                                                                                                                       |
| 9    | Engine and app restarts mid-turn lose neither the turn nor a queued message.                   | Service tests cover recovery with/without snapshots. The current real-adapter probe passed both service-recreation scenarios: queued-message recovery and pending-permission recovery. The engine live test restarts after its first reply, so that portion is not a mid-turn test. | Restart the actual engine mid-turn and, separately, the actual app; verify same generation, ordered replies, queued message IDs and no duplicate send. Also exercise a second live client taking over the host stream. **Engine chat service; Coordinator lifecycle; Chat panel: composer, send, queue and stop.** |
| 10   | Killed adapter is replaced on supervisor cadence; five failures raise attention.               | [Supervisor source][supervisor] and [restart accounting][restart] implement detection and attention. The engine live test kills Claude under a living adapter, which is a separate failure from killing the adapter itself.                                                         | Kill only the isolated adapter, measure replacement, then induce five consecutive failure passes and record the attention and retry timing. **Coordinator lifecycle on the chat backend.**                                                                                                                         |
| 11   | Flag and failure-panel fallback return a working terminal coordinator with handoff continuity. | [App fallback][fallback-binding] disables the flag; [reset handling][reset-ui] forces attached chat fallback without a fresh handoff. Existing saved handoff is subject to stale-state rules.                                                                                       | Exercise both routes and verify the terminal reply and actual handoff state. A prepared failure card proves neither a click nor continuity. **Coordinator lifecycle; Chat panel: conversation rendering; Handoff and engine prompts.**                                                                             |

## Additional spike gaps

These remain explicit acceptance cases rather than disappearing into a general “tests passed” verdict.

| Case                             | Required evidence                                                                                                                                                                                                                |
| -------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Real auto-mode classifier denial | Actual denial payload, panel state, chosen answer and resulting tool outcome; a permission request in `default` mode is insufficient.                                                                                            |
| Automatic compaction             | A long real session that reaches compaction automatically; compare the retained chat history with Claude's compacted transcript and verify the next turn. A synthetic compaction notice or `/compact` alone is insufficient.     |
| Second live client               | Replace an attached client while the real adapter streams; record the old connection closing, takeover boundary, replay position and subsequent reply without duplication. Sequential service reconnection is narrower evidence. |
| Clipboard and window behavior    | Repo-owner observation of the real paste gesture, focus, scrolling and on-screen window behavior. Off-screen `cacheDisplay` renders cannot establish these.                                                                      |
| Version skew beyond two patches  | Record exact adapter and Claude versions and exercise startup, auto mode, tools, permission answers and restart. A version string or one short conversation is not the full matrix.                                              |

## Operating the chat backend

This section describes the checked-in implementation. It is not evidence that the complete acceptance sequence succeeded.

### Processes and ownership

```text
SwiftUI app  -- Boss RPC / coordinator.chat -->  engine ChatService
                                                   |
                                            private Unix socket
                                                   |
tmux boss-coordinator pane: boss-agent-host --> ACP adapter --> Claude Code
```

The app owns the composer and rendering. The engine owns prompt ordering, permission replies, the reducer and lifecycle. The host relays and journals lines without interpreting ACP; Claude executes tools. Closing the app does not own or terminate the tmux process tree. An engine reconnect adopts the existing generation; a coordinator replacement creates a fresh generation and uses handoff for continuity, not ACP resume. See [service][service], [host contract][host], and [lifecycle][lifecycle].

The default adapter is the bundled **0.110.0** executable; its archive is checksum-pinned in root `MODULE.bazel`. The engine resolves it through `worker-bin`, not an implicit PATH fallback. `BOSS_COORDINATOR_ACP_ADAPTER_CMD` is an explicit diagnostic override. The installed Claude executable remains separate. Startup requires ACP v1, adapter version at least 0.110.0 and both Air capabilities; session setup selects the model, then auto mode, with dangerous permission bypass disabled. A newer version passing preflight is not proof of behavioral compatibility.

### Isolation and files

For acceptance, give the engine a unique, short socket such as `/tmp/boss-chat-acceptance-<unique>/engine.sock`. Unset inherited `BOSS_EVENTS_SOCKET` before launch. Point the app at that same socket with `BOSS_SOCKET_PATH` and `BOSS_ENGINE_AUTOSTART=0`; never launch the installed app to perform a worker capture. The [app capture instructions](../../app-macos/README.md#agent-capture-isolated-ui-screenshot) explain the quiet mode.

The socket **and its derived session directory must be outside `/private/tmp/claude-<uid>/`** (including the `/tmp` alias). The lifecycle now rejects that root because Claude skips project instructions there. Private directories and short socket names also matter: the host socket path must fit within 103 bytes on macOS.

| Location                                                                                                          | Purpose and interpretation                                                                                                                                                                         |
| ----------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Coordinator session directory (`<socket-stem>.boss-session` for isolation)                                        | App-rendered `CLAUDE.md`, `.claude/settings.local.json` and archived `.claude/handoff-brief.txt`; shared across backend switches.                                                                  |
| Claude's project memory directory, derived from that session path                                                 | Memory lives under Claude's project home, not in the chat generation. Keeping the session path preserves its project identity across backend switches; earlier spike S2 inspected this separately. |
| Sibling `*.coordinator-input/initial-prompt.txt`                                                                  | Private initial input, including handoff authorization. Do not publish its contents.                                                                                                               |
| Beside the tmux socket: `chat/host.sock` for the standard layout, or `<socket-stem>.chat/host.sock` for isolation | Engine-to-host relay socket. Connecting a second client takes over the stream; this is not a passive log-viewing endpoint.                                                                         |
| `coordinator-chat/<generation>/`, or `<socket-stem>.coordinator-chat/<generation>/` for isolation                 | Private generation directory containing the two logs, snapshot and stored images.                                                                                                                  |
| `wire.jsonl`                                                                                                      | Host-written, ordered wire traffic in both directions.                                                                                                                                             |
| `intent.jsonl`                                                                                                    | Engine-written prompt origin, queueing, dispatch and withdrawal history.                                                                                                                           |
| `snapshot.json`                                                                                                   | Reducer replay cache; missing/incompatible snapshots fall back to logs. Not an independent source of conversation truth.                                                                           |
| `images/`                                                                                                         | Engine-owned copies referenced by accepted prompts. Source clipboard/staging files are not the replay source.                                                                                      |
| Claude's own session transcript                                                                                   | What the model saw, including compaction; distinct from the chat history. See [coordinator usage](../run-token-usage.md#coordinator-sessions).                                                     |
| Engine diagnostic/audit logs and tmux pane stderr                                                                 | Startup, supervision and handoff stages; the adapter's stderr is forwarded to the pane, not included in `wire.jsonl`. See [forensic surfaces](../forensic-surfaces.md).                            |

Paths follow [lifecycle derivation][lifecycle], [generation storage][retention], and [app image paths][image-paths]. Do not derive an isolated path from production state or query the engine database directly. Use the engine's supported views for handoff and status. Generation directories are mode `0700`; the wire and intent logs are `0600` and can contain private prompt text and handoff credentials. Share only reviewed, redacted excerpts.

Retention preserves the live generation. Non-live generations expire after 14 days, then oldest-first pruning bounds their combined size at 256 MiB. These are the current [retention defaults][retention], based on a synthetic 250-turn measurement and an assumed turn rate; they are not measurements of a long real coordinator session. The live generation is not covered by that size cap.

### Reading the two logs

`wire.jsonl` records `seq`, `ts_ms`, `dir`, `line`, and optionally `invalid`. `line` is a JSON string containing the original protocol line; decode it separately. Order by `seq`, not wall-clock timestamps. `to_agent` means engine/client → adapter, and `from_agent` is the reverse. `invalid` means the host recorded unusable input and the line may be only a preview. See [wire record][wire].

`intent.jsonl` has its own sequence and a `type`: `queued`, `sent`, `requeued` or `withdrawn`. Join records by `intent_id`; join `sent.request_id` to the matching wire prompt. `queued` records retain origin, text, app client-message ID and image references. Queue acceptance precedes the app acknowledgement. A queued message with no wire prompt has not yet been delivered; a `sent` record alone also needs wire confirmation after crash recovery. See [intent format][intent].

The agent's permission requests have a separate ID space from the client's prompts. Always match **direction plus ID**. The same numeric ID in opposite directions is not a collision. On reconnect, the engine asks the host for replay with takeover fencing and waits for the socket-only takeover boundary before live writes; that boundary is not a journal record. See [host link][host-link].

For a first pass without printing prompt or credential contents, set `GEN` to the absolute path of the isolated generation and inspect metadata only:

```sh
jq -c '{seq, ts_ms, dir, invalid, rpc: (.line | try fromjson catch {} | {id, method, error_code: .error.code})}' "$GEN/wire.jsonl"
jq -c '{seq, ts_ms, type, intent_id, request_id, client_message_id, reason}' "$GEN/intent.jsonl"
```

These summaries omit message text and results. A full investigation may need private content review; omission from this summary does not mean the original record is harmless to publish.

For a missing reply, follow this sequence:

1. Identify the generation and app client-message ID from the isolated run. Find its `queued` intent; absent intent means no durable engine acceptance was established.
2. Find `sent` or `withdrawn`. A withdrawal records its reason, including Stop returning a draft, timeout, stale restart correlation, or unavailable image. A queue can legitimately wait for the active or autonomous turn.
3. Match a `to_agent` `session/prompt` and its `from_agent` response. Inspect intervening tool, permission and task updates. A pending permission can explain a turn waiting without text.
4. If the wire has the answer but the app does not, inspect fetch/resync and delta offsets. The app's push stream can drop events; fetch recovery is part of the protocol.
5. If no protocol progress explains the wait, inspect the isolated engine's diagnostic log and that generation's tmux pane stderr. Avoid inferring failure from the mere existence of a live pane.

### Reading failures

| Symptom                      | What to check next                                                                                                                                                                             |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Preflight refuses startup    | Exact missing binary, adapter version/capability, unsafe directory or socket-length error; repair the named cause rather than changing permissions broadly.                                    |
| Login-required state         | Installed Claude login and adapter authentication state. The fixture's login text is illustrative, not a diagnosis; the bundled adapter does not require an npm install.                       |
| Pane alive, session unusable | Claude can die while its adapter lives. Lifecycle health checks handle unusable-session errors and authentication failure; collect the actual error rather than relying only on pane liveness. |
| Reconnect never reaches live | Private socket ownership/peer PID, replay errors, and takeover-boundary progress. The service has a 10-second inactivity bound during takeover and a 5-second socket-write bound.              |
| Slow or failed reset         | Join app RPC send with `coordinator_chat_delivery_stage`, then handoff events. `intent_queued` is earlier than `prompt_sent`; handoff grace begins only after confirmed delivery.              |
| Repeated replacement         | Separate failed supervisor passes from successful replacements whose child immediately dies. Both have a five-event attention threshold; collect the reason and streak type.                   |

The supervisor's first delay is 500 ms, healthy/adopted passes use 10 seconds, hard failures wait 60 seconds, and repeated successful replacements back off 2, 4, 8, 16, 32 seconds up to 60 seconds. **The current code keeps retrying after raising attention**; the design's statement that it stays down at the ceiling is not an accurate operational description. These are source-derived timings, not an observed recovery latency; process startup and lock waits add time. See [supervisor][supervisor] and [restart accounting][restart].

Handoff audit stages are documented in [coordinator session handoff][handoff]. Keep credentials out of diagnostic excerpts, screenshots and PR bodies; raw wire/intent files are private evidence, while the app receives a redacted projection.

## Fallback runbook

**Choose normal reset for a responsive coordinator when a fresh handoff matters. The failure-panel shortcut deliberately skips a fresh handoff.** Neither route has full live acceptance in this report.

1. Record the failure text, backend, generation and last confirmed message. Preserve relevant private logs before replacement; do not delete journals to make a session appear healthy.
2. For a responsive chat session, disable `coordinator_native_chat` in Settings, then use **Reset Coordinator** and its confirmation. The flag applies on the next start/reset and does not itself kill a healthy session. Normal reset requests a fresh handoff before replacement.
3. For a failed chat session, use **Switch to terminal coordinator** in its failure card. With an attached chat token, this disables the flag and sends a forced reset. With no attached session after failed startup, disabling the flag triggers engine-side attach recovery. Do not promise that this shortcut saves the latest conversation context.
4. If normal handoff delivery fails, the existing UI can offer **Reset anyway (no fresh handoff)**. Use that only when willing to resume from an older handoff or restate context. A lifecycle-busy error instead means retry normal reset; it does not justify a force action.
5. Verify the terminal coordinator actually accepts a message and that its first reply states the handoff condition. A new pane alone is insufficient. Confirm critical facts before acting on an older saved brief.

The five states are **HANDOFF PRESENT**, **HANDOFF STALE**, **NO HANDOFF AVAILABLE**, **NO HANDOFF: none is expected**, and **HANDOFF UNREADABLE**. A forced reset marks an existing saved handoff stale even when the outgoing session wrote it. The engine never reconstructs a fresh handoff from the wire log. See [handoff state definitions][handoff].

To return to chat after diagnosing the failure, enable the flag and reset through the normal handoff flow. Verify the backend and first reply again. Do not treat fallback or re-enabling as a successful parity run or authorization to change the default.

## Proposed design status refresh

The following is the replacement status content to carry into [the design][design] after the evidence is reviewed; that file is unchanged here:

> Refreshed 2026-12-03. The durable agent host, conversation reducer and queue, engine chat service and lifecycle, handoff transport, SwiftUI conversation/composer/permissions/images, and bundled ACP adapter are implemented. `coordinator_native_chat` remains default off. The earlier spike passed its limited gate; the eleven-item parity gate has not passed through a scripted isolated app. See the coordinator chat parity report for component observations and remaining gaps. Open acceptance includes auto-classifier denial, automatic compaction, live client takeover, real clipboard/on-screen behavior, broader version-skew coverage, complete restart/handoff/fallback scenarios and supervisor failure-attention timing. A default flip still requires full parity evidence followed by the repo owner's soak.

The design should also reconcile its ceiling description with the current retry behavior and describe the forced fallback's stale-handoff semantics. These are documentation discrepancies against existing behavior, not proposals to change that behavior here.

## Follow-up implementation and documentation

1. **Add the isolated scripted-app acceptance driver.** Extend `app-macos/Sources/BossCoordinatorChatCapture.swift` or a small companion, with usage in `app-macos/README.md`. Reuse normal app registration, composer/send/cancel/permission bindings, fetch/resync and capture machinery. Require an explicitly isolated socket, keep it outside Claude's temporary root, send fixed harmless messages/answers, wait on observable state instead of sleeps, and capture each step. Preserve journal/intent ranges and redact secret/account fields in published excerpts. Do not count `loadFixture` as live evidence.
2. **Complete the acceptance ledger without folding fixes into it.** Run all eleven entries and the additional spike cases against the bundled adapter and real login. Record versions, step inputs, actual outcomes, captures and correlated journal excerpts. Report failures against the named design entry. Leave real paste/on-screen observations to the repo owner; keep the default flip gated while evidence is open.
3. **Publish the operator references and refreshed design status.** Extract this report's operations section to `docs/coordinator-chat-panel.md` and fallback section to `docs/runbooks/coordinator-chat-fallback.md`; add their discoverability links through the root `CLAUDE.md` operational list (currently routed through `docs/operational-docs.md`). Update the design's status with actual evidence and reconcile the two source/documentation discrepancies above. All these paths are under `tools/boss/` except root `CLAUDE.md`.

[design]: ../designs/native-swiftui-coordinator-chat-panel.md
[spike]: coordinator-acp-spike.md
[capture]: ../../app-macos/Sources/BossCoordinatorChatCapture.swift
[capture-dispatch]: ../../app-macos/Sources/BossRevealCapture.swift
[live-test]: ../../engine/core/tests/coordinator_chat_live.rs
[handoff-live-test]: ../../engine/core/tests/coordinator_chat_handoff_live.rs
[live-tools]: ../../engine/core/tests/chat_live_tools.bzl
[service-tests]: ../../engine/coordinator-chat/tests/service.rs
[lifecycle]: ../../engine/core/src/coordinator_tmux/chat_backend.rs
[handoff]: ../coordinator-session-handoff.md
[supervisor]: ../../engine/app/src/app/server/startup_attentions.rs
[restart]: ../../engine/core/src/coordinator_tmux.rs
[fallback-binding]: ../../app-macos/Sources/ChatViewModel+CoordinatorChat.swift
[reset-ui]: ../../app-macos/Sources/ChatViewModel+BossSession.swift
[service]: ../../engine/coordinator-chat/src/service.rs
[host]: ../../agent-host/src/lib.rs
[retention]: ../../engine/coordinator-chat/src/retention.rs
[image-paths]: ../../app-macos/Sources/CoordinatorChat/CoordinatorChatAttachments.swift
[wire]: ../../agent-host/src/journal.rs
[intent]: ../../engine/coordinator-chat/src/intent.rs
[host-link]: ../../engine/coordinator-chat/src/service/host_link.rs
[probe]: ../../engine/coordinator-chat/tests/live_adapter.rs
