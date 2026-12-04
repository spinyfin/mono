# Bundled Claude ACP adapter

Boss ships `0.110.0-boss.2`, a maintained patch of upstream
`agentclientprotocol/claude-agent-acp` v0.110.0. Boss maintains this patch
to expose authoritative native subagent launch modes and API retry activity.
`MODULE.bazel` pins the source archive
and Bun 1.4.5 with SHA-256 digests. `repositories.bzl` applies
`native-launch.patch` and `api-retry.patch`, and downloads runtime dependencies using the exact URLs,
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
complete object means the `foreground` default. Missing input, malformed input,
partial streaming input, and restored launches without their original input
remain `unknown`. Saved-history replay uses the persisted launch input when it
is available. Neither turn completion nor task duration establishes launch mode.
A resumed generation always reports `unknown` and does not inherit its previous
generation's mode (the SDK reports resumed subagents as backgrounded regardless
of how they originally launched).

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

On upgrade, update the source URL/digest and Bun pins deliberately, rebase the
patch against upstream, review lockfile dependencies and licenses, update the
patched version and smoke-test expectation, and rerun the contract and packaging
tests. Keep `LICENSE` in sync with upstream. Remove each maintained patch only
once an upstream release provides the equivalent launch or retry contract.

Existing live coordinator processes are adopted across engine restarts. They
keep their loaded adapter until the session is reset. After updating Boss, the
repo owner can use **Reset Coordinator…** to start the patched adapter; new
coordinator sessions use it automatically.
