# Bundled Codex ACP adapter

Boss ships `2.14.1-boss.3`, a maintained patch of upstream
`agentclientprotocol/codex-acp` v2.14.1, together with the matching native
Codex CLI `0.177.3`. Claude remains the default coordinator driver; this
package is the optional Codex runtime.

Cancelled prompt responses include `_meta.bossCancellation`: the native
turn ID and observed client-cancel, request-abort and session-close flags.
Root completion updates also carry `completedTurnStatus`. These facts
contain no prompt, transcript, error text or credentials; a native
interruption without a client-cancel signal is not labelled a user Stop.
The engine's default-on `coordinator_turn_cancellation` flag controls
structured lifecycle logging and scopes failed Stop replay to the
original unfinished turn.

`MODULE.bazel` pins the source archive, Bun 1.4.5, and the Darwin CLI /
code-mode-host assets with SHA-256 digests. `repositories.bzl` applies
`boss.patch` and downloads runtime dependencies using the exact URLs,
SHA-512 integrity values and nested paths in the pinned upstream npm
lockfile. It runs no install scripts and excludes optional
`@openai/codex-{os}` packages. Build actions have all source/dependency
inputs declared and require no downloads.

The compiled adapter looks for a sibling `codex-cli` next to
`process.execPath` (the installed `Resources/bin` layout and engine
runfiles). `CODEX_PATH` still overrides that lookup. The bundled CLI is
named `codex-cli`, never `codex`: the worker Codex binary is a different
pin and already occupies that name.

`boss.patch` also stamps the adapter version and makes
`CodexSubagentEventRouter.wait()` return `"settled"` immediately, matching
the standard subagent router, so native subagent rows can stay without
holding `session/prompt` open. Successful prompt cleanup preserves running
children; cancellation, failure, session close and app-server loss still
terminate them.

The AIR handshake advertises `nativeSubagentLaunchMode`. Supported native
`started` activity or a correlated `spawnAgent` reports a background launch;
`fork_turns` controls inherited context, not scheduling. Reopened native
child turns and history's supported start/interact generations also report
background mode. Unsupported or missing activity signals without a correlated
spawn, including terminal-only history, retain unknown mode. Explicit waits
remain ordinary tool calls and do not relabel the launch as foreground.
The default-on engine flag `codex_child_launch_mode` restores unknown Codex
modes on subsequent chat fetches and pushes without changing execution,
approval policy, or Claude reporting.

The steering extension advertises `_meta.steering.acknowledgedInput`.
Boss sends `_session/steering` with `expectedTurnId`,
`acknowledgeInsertion: true`, and `idleBehavior: "promptRequired"`.
The adapter forwards the expected identity to native `turn/steer` and
acknowledges `injected` with that turn's ID only after the matching user
input insertion event. If the turn ends first, it returns `promptRequired`
without starting another turn. Root turn-start and turn-complete metadata
keep the chat service's identity current; child events cannot change it.

The engine's default-on `coordinator_codex_steering` runtime flag controls
new steering attempts. Disabling it restores completion-time queuing;
already dispatched input still settles through the acknowledgement path.
Adapters without the acknowledgement capability, explicit `queue_only`
input, slash commands, engine messages, and other drivers keep separate
turns. Approval requests must be answered explicitly before queued input
can steer. An ambiguous delivery remains pending and is never replayed
automatically.

The `adapter` target compiles upstream's `src/index.ts` with Bun, disabling
project dotenv and bunfig autoload as upstream does. Compilation requires
an executor matching the target OS and CPU; it never downloads a
cross-runtime. The adapter, CLI, and code-mode host are macOS-only, like
the bundled Claude adapter.

The signed adapter smoke test verifies ad-hoc signing with the installer's
adapter JIT entitlements, re-signs `codex-cli` and `codex-code-mode-host`
with `codex-cli.entitlements` (JIT and unsigned executable memory) and
checks host startup only (without creating a V8 isolate or exercising JIT).
It checks the patched version, ACP `initialize` /
`session/new` without a production login, waits for a `session/close`
JSON-RPC result, and then requires exit 0 with no `shutdown_timed_out`.

## Validation and maintenance

Run through Bazel:

```sh
bazel build //tools/boss/codex-agent-acp:adapter //tools/boss/codex-agent-acp:typecheck
bazel test //tools/boss/codex-agent-acp:adapter_test //tools/boss/codex-agent-acp:patch_test
```

The packaged executable tests run on macOS.

`patch_test` exercises the production native steering and insertion tracker
with controlled app-server events. The coordinator-chat `service_test`
uses the real agent host with a scripted child to hold a tool wait across
a service reconnect, accept and answer two inputs before the original
work completes once, and verify rejection, Stop races, approval gating,
runtime disablement, explicit queue intent, and replay.

On upgrade, update the source URL/digest, CLI asset checksums, and Bun pins
deliberately, rebase `boss.patch` against upstream, review lockfile
dependencies and licenses, update the patched version and smoke-test
expectation, and rerun the packaging tests. Keep `LICENSE` in sync with
upstream. openai/codex LICENSE and NOTICE are fetched with the CLI archive
and bundled under `Resources/licenses/codex-cli`. Remove the wait() patch
only once an upstream release settles native subagents without holding the
prompt open.
