# Bundled Claude ACP adapter

Boss ships `0.110.0-boss.1`, a maintained patch of upstream
`agentclientprotocol/claude-agent-acp` v0.110.0. The repo owner approved
building the patched adapter in mono. `MODULE.bazel` pins the source archive
and Bun 1.4.5 with SHA-256 digests. `repositories.bzl` applies
`native-launch.patch` and downloads runtime dependencies using the exact URLs,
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

For the AIR `nativeSubagentSessions` route, `subagent_spawned` includes:

- `launchMode`: `foreground`, `background`, or `unknown` (always present).
- `launchTool`: the actual tool name when observed, normally `Agent` or `Task`.
- `launchToolCallId`: the corresponding tool call ID when known.

Only complete Agent/Task input establishes mode. Boolean `run_in_background`
selects background or foreground; omission in a complete object means the
foreground default. Missing input, malformed input, partial streaming input,
and restored launches without their original input remain unknown. Saved-history
replay uses the persisted launch input when it is available. Neither
turn completion nor task duration establishes launch mode. A resumed generation
does not inherit its previous generation's mode.

If input arrives after the spawn, `subagent_launch_update` carries
`subagentSessionId` and the same launch fields, addressed to the child's
immediate parent. Consumers merge these fields into the existing native row;
it is not another spawn and does not reopen or finish the child. A late update
can enrich a finished row. Repeated identical facts produce no extra update.
The existing `subagent_state_update` remains authoritative for child completion.
Agent/Task calls remain suppressed in the native route.

## Validation and maintenance

Run through Bazel:

```sh
bazel build //tools/boss/claude-agent-acp:adapter //tools/boss/claude-agent-acp:typecheck
bazel test //tools/boss/claude-agent-acp:contract_test //tools/boss/claude-agent-acp:adapter_test //tools/boss/claude-agent-acp:live_test_adapter_test
```

The contract executable compiles the patched renderer, field tracker and native
runtime from the same external source tree used for the distribution. It checks
both tools, explicit/default/unknown modes, partial and late input, nested child
ownership, restoration, and native terminal events. It needs no credentials.
The packaged executable tests run on macOS; the contract also builds on Linux.

On upgrade, update the source URL/digest and Bun pins deliberately, rebase the
patch against upstream, review lockfile dependencies and licenses, update the
patched version and smoke-test expectation, and rerun the contract and packaging
tests. Keep `LICENSE` in sync with upstream. Remove the maintained patch only
once an upstream release provides an equivalent authoritative launch contract.
