# Bundled Claude ACP adapter

Boss ships `0.110.0-boss.5`, a maintained patch of upstream
`agentclientprotocol/claude-agent-acp` v0.110.0. Boss maintains this patch
to expose authoritative native subagent launch modes, API retry activity,
verified session context limits, subagent lifecycle durations, and correct
autonomous turn boundaries; see the contracts below.
`MODULE.bazel` pins the source archive
and Bun 1.4.5 with SHA-256 digests. `repositories.bzl` applies
`native-launch.patch`, `api-retry.patch`, `lifecycle.patch`, and `turn-lifecycle.patch`, and downloads runtime dependencies using the exact URLs,
SHA-512 integrity values and nested paths in the pinned upstream npm lockfile.
It runs no install scripts and excludes optional Claude CLI binaries. Build
actions have all source/dependency inputs declared and require no downloads.
Boss continues to select the user's Claude through `CLAUDE_CODE_EXECUTABLE`.

The `adapter` target compiles upstream's binary entry point with Bun, disabling
project dotenv and bunfig autoload as upstream does. It produces the same
single-executable layout expected by the app and installer. Compilation requires
an executor matching the target OS and CPU; it never downloads a cross-runtime.
The signed adapter smoke test verifies ad-hoc signing with the installer's entitlements, version,
CLI override, and ACP initialization without a Claude login.

## Autonomous turn contract

An autonomous `async_task_spawned` with `taskType: "turn"` starts at a model
request (`system/status: requesting`), root assistant output, or an explicitly
reported scheduler fire, when no client prompt owns the cycle. A session-wide
`running` transition alone does not establish a root model turn: it also covers
background activity and transcript-only notification wakes. Those wakes may
never produce a model result, so announcing a turn for them leaves clients
waiting forever for its terminal update. Both copies of a duplicate notification
still pass through the normal task and transcript handlers.

Actual autonomous turns retain their existing result/idle completion handling.
Clients continue to hold queued prompts until those turns finish. The regression
in `//tools/boss/engine/coordinator-chat:service_test` uses the production adapter
with a fake SDK stream, through the real agent host and chat service. It replays
`end_turn`, then duplicate transcript-only notifications 2.3 seconds apart,
including an intervening idle and a session-wide running wake without a root
request or result. It checks Idle and prompt delivery while the stream stays
open, then checks that a real model request holds the queue until its result.

## Native launch contract

For AIR clients, the `initialize` response advertises `nativeSubagentLaunchMode`
under `_meta.jetbrains.air.capabilities`. Clients use this capability (not only
the semver prefix) to distinguish the patched adapter from stock `0.110.0`, and
should fall back to `unknown` explicitly when the capability is absent.

For the AIR `nativeSubagentSessions` route, `subagent_spawned` includes:

- `launchMode`: `foreground`, `background`, or `unknown` (always present).
- `launchTool`: the actual tool name when observed, normally `Agent` or `Task`.
- `launchToolCallId`: the corresponding tool call ID when known.

For non-resumed launches, the SDK's `task_started.is_backgrounded` boolean is
authoritative: `true` yields `background` and `false` yields `foreground`,
winning over any tool-input value (including late or conflicting input). When
`is_backgrounded` is absent, complete Agent/Task input establishes mode: boolean
`run_in_background` selects `background` or `foreground`, and omission in a
complete object means the tool's default, `background`. Missing input, malformed
input, partial streaming input, and replayed launches without their original
input remain `unknown`. Saved-history replay uses the persisted launch input when
it is available. Neither turn completion nor task duration establishes launch
mode.

A resumed generation reports `background`, whatever its previous generation's
mode was, because Claude Code always resumes a subagent in the background. This
also holds for an agent from before a restart. When a running foreground agent is
moved to the background (`task_updated` with `is_backgrounded: true`),
`subagent_launch_update` reports `background`.

Claude Code sends the lifecycle of a resumed run under the `SendMessage` call
that resumed it, but the run's messages and tool calls under the `Agent` call
that first launched the agent. The adapter routes that output to the current
generation, and still matches a late end of the first launch to the generation
that the launch started.

If input arrives after the spawn, `subagent_launch_update` carries
`subagentSessionId` and the same launch fields, addressed to the child's
immediate parent. Consumers merge these fields into the existing native row;
it is not another spawn and does not reopen or finish the child. A late update
can enrich a finished row. When `task_started.is_backgrounded` already set an
authoritative mode, late input may still populate `launchTool` but never
overrides `launchMode`. Repeated identical facts produce no extra update.
The existing `subagent_state_update` remains authoritative for child completion.
Agent/Task calls remain suppressed in the native route.

## API retry contract

Every SDK `system/api_retry` and legacy CLI `system/api_error` event is
forwarded immediately as `session/update`. A standard `agent_message_chunk`
contains fallback text and `_meta["dev.spinyfin.boss/apiRetry"]` holds `message`,
`retrying`, and (when retrying) `attempt`, `maxRetries`, and `retryDelayMs`.
The legacy `error.formatted` text is preserved; SDK events without that text
use the existing provider-error formatter. No client capability, authentication
error category, or duplicate-event filter suppresses these updates.
This uses ACP's [metadata extension mechanism](https://agentclientprotocol.com/protocol/v1/extensibility).

Boss consumes this metadata as transient connection state, redacts credentials,
and shows it below the conversation while a turn is open. Normal message,
thought, or tool activity clears it, as does turn completion or cancellation.
A legacy API error without retry fields becomes an error notice in the transcript;
terminal prompt RPC errors retain their existing error notice and turn boundary.

## Session context limit contract

For AIR clients, the `initialize` response advertises `sessionContextLimit`
under `_meta.jetbrains.air.capabilities`. Clients use this capability together
with `_meta["_claude/contextLimit"]` on `usage_update` notifications to
distinguish runtime-reported session limits from stock `0.110.0`'s unverified
`size` field (which seeds a hardcoded `1_000_000` default and overwrites
`getContextUsage` with `result.modelUsage.contextWindow`).

The patched adapter never seeds `size` from a constant or model-name cache. It
reads `query.getContextUsage({ detail: "summary" })` in the background at
session start, on model switches, on settings reloads, after local slash
commands, and at turn boundaries:

- When `isAutoCompactEnabled` is not `false` and `autoCompactThreshold` is a
  positive number, `usage_update.size` reports `autoCompactThreshold` (the
  token count where automatic compaction fires) and
  `_meta["_claude/contextLimit"]` carries `{ "kind": "auto_compact", "window": <rawMaxTokens> }`.
- When auto-compaction is disabled (`isAutoCompactEnabled === false`) or the
  CLI omits `autoCompactThreshold` while reporting a positive `rawMaxTokens`
  (or when `result.modelUsage.contextWindow` arrives before `getContextUsage`
  settles), `usage_update.size` reports that window and
  `_meta["_claude/contextLimit"]` carries `{ "kind": "context_window" }`.
  `result.modelUsage.contextWindow` never overwrites a limit learned from
  `getContextUsage`.
- Before any runtime source reports a positive limit for the current model (or
  if a post-switch read fails), `usage_update.size` is `0` and
  `_meta["_claude/contextLimit"]` is omitted.

## Validation and maintenance

Run through Bazel:

```sh
bazel build //tools/boss/claude-agent-acp:adapter //tools/boss/claude-agent-acp:typecheck
bazel test //tools/boss/claude-agent-acp:contract_test //tools/boss/claude-agent-acp:adapter_test //tools/boss/claude-agent-acp:live_test_adapter_test
```

The contract executable overlays `contract.ts` onto the patched external source
tree at build time (keeping test-only code out of the production adapter inputs)
and compiles the patched renderer, field tracker, native runtime, and
`ClaudeAcpAgent` (`initialize` and `replaySessionHistory`). It checks capability
advertisement, `task_started.is_backgrounded` precedence, both tools,
explicit/default/unknown modes, partial and late input, nested child ownership,
restoration, saved-history replay wiring, and native terminal events. It needs
no credentials. The packaged executable tests run on macOS; the contract also
builds on Linux.

On upgrade, update the source URL/digest and Bun pins deliberately, rebase
`native-launch.patch`, `api-retry.patch`, and `lifecycle.patch` against upstream
in that order (as applied by `repositories.bzl`), review lockfile dependencies and licenses, update the
patched version and smoke-test expectation, and rerun the contract and packaging
tests. Keep `LICENSE` in sync with upstream. Remove each maintained patch only
once an upstream release provides the equivalent launch, retry, or lifecycle
contract.

Existing live coordinator processes are adopted across engine restarts. They
keep their loaded adapter until the session is reset. After updating Boss, choose
**Reset Coordinator…** to start the patched adapter; new coordinator sessions use
it automatically.

## Agent lifecycle timing

`lifecycle.patch` also reports per-result SDK `modelUsage` increments and the result UUID
in `usage_update._meta["dev.spinyfin.boss/modelUsage"]`. Every result reports it,
including autonomous turns and results without assistant output. Increments are
derived before journalling, and omitted classes remain absent. Boss journals these
updates and persists identified increments for background coordinator accounting;
the context-window `used` field is never treated as billed usage.

`lifecycle.patch` forwards the SDK's `task_notification.usage.duration_ms` as
`subagent_state_update.durationMs`. A terminal `task_updated` can arrive first;
the later notification enriches the same terminal child without reopening it or
changing its outcome. Foreground completion held for transcript delivery keeps
that duration too. Missing or invalid durations remain absent.

Native lifecycle events require the `nativeSubagentSessions` client handshake.
Already-running coordinator hosts retain their original handshake and binary:
Reset Coordinator starts a new host with lifecycle reporting. Old journals that
only contain an asynchronous launch result cannot establish its final outcome;
they retain unknown status rather than guessed status. Live background or
unparseable root launches without native spawn events produce one diagnostic
per tool call; journal replay and foreground calls stay quiet.
The contract test compares emitted native event sequences with the checked-in
engine reducer fixture, so changes to event order, state spelling, or duration
placement require updating both sides together.
