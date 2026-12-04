# Bundled Claude ACP adapter

Boss ships `0.110.0-boss.2`, a maintained patch of upstream
`agentclientprotocol/claude-agent-acp` v0.110.0. Boss maintains this patch
because no upstream release emits an authoritative launch mode for native
subagents; see [Native launch contract](#native-launch-contract) below.
`MODULE.bazel` pins the source archive
and Bun 1.4.5 with SHA-256 digests. `repositories.bzl` applies
`native-launch.patch`, then `lifecycle.patch`, and downloads runtime dependencies using the exact URLs,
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

On upgrade, update the source URL/digest and Bun pins deliberately, rebase both
`native-launch.patch` and `lifecycle.patch` against upstream in that order (as
applied by `repositories.bzl`), review lockfile dependencies and licenses, update the
patched version and smoke-test expectation, and rerun the contract and packaging
tests. Keep `LICENSE` in sync with upstream. Remove the maintained patch only
once an upstream release provides an equivalent authoritative launch contract.

## Agent lifecycle timing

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
