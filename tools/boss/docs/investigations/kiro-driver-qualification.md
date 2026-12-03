# Kiro terminal, permission and accounting qualification

- Date: 2026-12-03 UTC.
- Status: **conditionally qualified** for a local Mac, as amended on 2026-12-03. The first verdict on this evidence was not qualified; the [design amendment](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#qualification-amendment--2026-12-03) records the terms.
- Provenance: qualification of [the Kiro worker design](../designs/add-kiro-kiro-cli-as-a-worker-driver.md), introduced in [mono#4140](https://github.com/spinyfin/mono/pull/4140).
- Repository baseline: `98473baa`.
- Scope: installed CLI observations, reproducible probes, embedded redacted records, and a design amendment; no driver implementation.

Kiro's local headless interface can preserve a conversation, expose correlated turn records, and report credits. The [hook, terminal and accounting follow-up](kiro-hook-and-accounting-followup.md) adds repeated failure probes, actual terminal prompt/cancel/exit/resume trials, a native-ask candidate, and an input-padding credit estimate. Authentication isolation and mediation of capabilities beyond file reads are still unmeasured; under the amended verdict they are evidence the implementation entries must produce. Exact token accounting is not available from Kiro and is no longer required of it: credits are the usage unit.

## Verdict

**Kiro is conditionally qualified as a worker driver on a local Mac.** The repo owner approved this verdict on 2026-12-03. It replaces the first verdict on the same evidence, which was not qualified. The measurements have not changed. What changed is the decision about which gaps block the driver and which are specified work. The terms are:

1. **Permissions.** Native ask with a PermissionRequest hook is the enforcement path. The demonstrated gap was in the other configuration, an outer hook protecting an otherwise trusted tool: explicit denial works, and an adapter supervisor can convert child errors into denials, but timing out that supervisor still allows the read. Under native ask, approval-hook failure prevented reads in headless trials. In the terminal, a missing or timed-out approval hook left an unanswered prompt and no completed read during the five-second observation window, and the read ran only after explicit authorization. A competing PreToolUse allow bypassed PermissionRequest, so the design requires the driver to own and verify its Kiro configuration and to refuse to start on a mismatch. It also requires an unanswered prompt to be detected and failed without ever allowing the call, and each capability beyond file reads to be qualified before it is exposed.
2. **Cost accounting.** Exact provider token/cache counters remain unavailable in the inspected records. Credits are therefore the authoritative usage unit for Kiro runs: recorded as their own unit, never converted into tokens, and left out of token comparisons. The follow-up's input-only context-estimate slope is a documented approximate reference, not an accounting factor.
3. **Terminal control.** A committed PTY controller measured the terminal controls. Escape cancels the current turn without a normal Stop, and queued work then runs in a new turn. Stop stdin carries no turn identity. Ctrl-C needs confirmation. Explicit resume preserves history. The design's control contract is written against these.
4. **Hosts.** Local Mac only. Remote host install is out of scope.

Kiro allocation stays at zero. This evidence does not establish that every terminal configuration is infeasible, and it selects no other transport.

Qualification no longer blocks the seven downstream implementation entries. Each starts on the entry condition recorded [below](#revised-implementation-entry-conditions) and in the design's task breakdown. Merging this investigation and its amendment adds no driver and admits no production traffic; end-to-end acceptance and enablement by the repo owner remain.

## Method and evidence boundaries

The initial checkout was clean. Repository inspection covered the design, [operational index](../operational-docs.md), [prompt delivery](../worker-prompt-delivery.md), and `engine/driver/src/{registry.rs,agy/hooks.rs}`. The registry still rejects production `StdoutJsonl` ingress and `OneTurnPerProcess`; a successful headless command cannot substitute for the selected persistent pane.

Trials used ordinary noninteractive command invocations, private temporary fixture directories, and harmless marker files. Permission fixture profiles requested only `read_file` and disabled MCP JSON and Powers; observed tool calls were reads, with no delegation or repository edits. Each fault case ran once, except timeout, which received a second probe with an additional completion sentinel. Results are functional observations, not reliability statistics.

The initial investigation ran no terminal trials, for the reason [recorded below](#why-the-first-attempt-ran-no-terminal-trials). The follow-up closes that evidence gap with an explicitly scripted direct-exec PTY harness: prompts and keys are visible in source, no shell accepts injected commands, and both terminal output and native records are captured. Headless signal cancellation remains distinct from terminal Ctrl-C/Escape. The initial matrix below is historical; the follow-up's terminal results govern those rows now.

Fixture configuration and raw output remained in a private temporary directory. This document embeds the records needed to review the conclusions rather than publishing raw account/session stores. Paths become `/TRIAL/...`; session, turn, message, request and tool-call identifiers become stable descriptive aliases. Account identity, reasoning signatures, internal reasoning content, and generated system prompts are omitted. JSON fragments labelled “projection” retain selected observed fields rather than pretending to be full records. Numeric credit values below are preserved as emitted.

### Why the first attempt ran no terminal trials

The first attempt at this qualification delivered headless evidence only. It sent no keystrokes to a terminal session and ran no terminal permission trial.

The cause was a reading of a rule, not a limit of the environment. The attempt ran in an unattended worker session. The rules for such a session require every command to be visible and disallow interactive sessions driven through stdin. The first attempt read those rules as excluding any program that holds a terminal open and types into it, which is what a PTY controller does. Its deliverable also excluded prototype code. So it stayed with one-shot headless commands and recorded the terminal rows of the matrix as unrun.

That reading was too broad. The rule's concern is input a reviewer cannot see, such as keys typed by hand into a live shell. The follow-up's [controller](kiro-driver-artifacts/terminal_probe.py) is a committed script that executes the CLI directly on a private PTY, with no shell or tmux server accepting input. Every prompt, approval selection and key is literal in its source and recorded in its log beside the terminal output. No guardrail rejected the invocation.

The gap mattered. The first verdict was written without terminal evidence for prompt delivery, Stop, cancellation, exit or approval prompts, and the headless signal trial could not stand in for them. The [scripted terminal trials](kiro-hook-and-accounting-followup.md#scripted-terminal-trials) supply that evidence, and the amended verdict rests on it.

## Version and host inventory

| Surface                  | Command or evidence                                  | Observed result                                                        |
| ------------------------ | ---------------------------------------------------- | ---------------------------------------------------------------------- |
| Local OS                 | `uname -sm`; `sw_vers`                               | Darwin arm64; macOS 27.0.1, build 26A434                               |
| Local executable         | `command -v kiro-cli`; `kiro-cli --version`          | `/Users/brianduff/.local/bin/kiro-cli`; `kiro-cli 3.8.1`               |
| Executable identity      | `shasum -a 256 /Users/brianduff/.local/bin/kiro-cli` | `433df44c1e94a4c3c90008b99fbd3e323977c24f6b08d0695aeb95f5f479f2c6`     |
| Backend identity         | Generated fixture `kiro.log`, user-agent record      | `KiroCLI/3.8.1 KAS/0.66.145`, `acp-client/kiro-cli-non-interactive`    |
| Stream envelope          | First record of authenticated probes                 | `payloadSchema=acp`, `acpProtocolVersion=1`, `engine=v3`               |
| Native session schema    | Fixture `session.json`                               | `schemaVersion="1.0.0"`, `dataModelVersion=1`                          |
| Model inventory          | `kiro-cli chat --list-models --format json`          | 24 entries; default `auto`; prices labelled `Credit`                   |
| Permission fixture model | Explicit flags and persisted session metadata        | `claude-sonnet-5.5`, effort `low`; retained after resume               |
| Saved CLI settings       | `kiro-cli settings list --format json`               | `{}`; does not prove all configuration scopes are empty                |
| Remote candidate         | SSH to `anaplian`, `uname -sm`; `sw_vers`            | Darwin arm64; macOS 27.2.1, build 26B131                               |
| Remote executable        | SSH `command -v kiro-cli; kiro-cli --version`        | Exit 127, `zsh:1: command not found: kiro-cli`                         |
| Remote standard paths    | Executability checks below                           | None of the three paths executable; no remote Kiro version established |

`anaplian` was selected from the existing [remote-host investigation](cube-lease-purpose-and-boss-simplification.md) and configured SSH aliases. That identifies a concrete candidate, not an authoritative current worker inventory. The design does not name the intended remote machine. This report makes no Linux qualification claim and does not substitute a Bazel executor for a worker host.

The remote probes were read-only and used existing host-key verification:

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 \
  anaplian 'uname -sm; command -v kiro-cli; kiro-cli --version'

ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10 \
  anaplian 'sw_vers; for bin in /Users/brianduff/.local/bin/kiro-cli /opt/homebrew/bin/kiro-cli /usr/local/bin/kiro-cli; do if test -x "$bin"; then "$bin" --version; else printf "not executable: %s\n" "$bin"; fi; done'
```

The second command exited 0 because the path checks completed; that is not a successful CLI admission. Installation, login, host selection and remote mutation were not performed. Under the amended verdict, installing Kiro on a remote host is out of scope, so this discovery is inventory and not a pending task.

## Trial matrix

“Observed” applies only to the named surface and version. “Unqualified” means the required property has not been demonstrated; it does not mean an upstream feature is universally absent.

| Probe                       | Configuration/action                                           | Result and evidence                                                                                                 | Qualification consequence                                                                                                 |
| --------------------------- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Auth identity               | Original HOME, `whoami --format json`                          | Exit 0; Google identity, account fields redacted                                                                    | Identity hint only                                                                                                        |
| Empty HOME                  | Fresh HOME and XDG roots, no inherited credentials             | `whoami` exit 1, `{"account":null}`                                                                                 | HOME replacement does not provision authentication                                                                        |
| Empty HOME inference        | Same environment; explicit V3 headless marker prompt           | Exit 1, `runError.stage=auth`, no session                                                                           | Missing-login classification observed                                                                                     |
| Private KIRO_HOME           | Original HOME, fresh absolute KIRO_HOME, sanitized environment | `whoami` exit 0; marker inference exit 0                                                                            | Configuration/session relocation works; authentication still available through original HOME                              |
| Same KIRO_HOME, empty HOME  | Reuse the profile above, change HOME to the empty root         | `whoami` exit 1, `{"account":null}`                                                                                 | Profile alone is not a proven portable credential store                                                                   |
| Read control                | Explicit trusted `read_file`, no PreToolUse guard              | Tool completed, returned `KIRO_READ_MARKER`; CLI exit 0                                                             | Control establishes a real tool invocation                                                                                |
| Explicit guard denial       | PreToolUse consumes input, exits 2                             | Tool failed before execution; CLI exit 0                                                                            | Denial wins over the tested native trust flag                                                                             |
| Ordinary guard failure      | PreToolUse exits 1                                             | Tool completed with marker; CLI exit 0                                                                              | Generic nonzero exit is not fail-closed                                                                                   |
| Malformed decision output   | PreToolUse prints `invalid-json`, exits 0                      | Tool completed with marker; CLI exit 0                                                                              | No valid decision does not imply deny                                                                                     |
| Missing guard executable    | PreToolUse invokes `/nonexistent/kiro-qualification-hook`      | Tool completed with marker; CLI exit 0                                                                              | Missing command does not preserve mandatory interception                                                                  |
| Guard timeout               | Hook timeout 1 second; command sleeps 2 seconds                | Tool completed; second probe entered hook but never wrote its after-sleep sentinel                                  | Timeout failure is not fail-closed in these headless probes                                                               |
| Competing workspace allow   | Profile exits 2; trusted workspace hook returns allow          | Both hooks recorded input; tool failed                                                                              | Tested workspace allow did not override explicit denial                                                                   |
| Prompt rejection            | UserPromptSubmit exits 2                                       | Exit 1, `UserPromptBlockedError`, no tool result                                                                    | Headless prompt blocking works in this installed version                                                                  |
| PermissionRequest allow     | Untrusted read outside cwd; explicit allow JSON                | Hook ran; tool completed with `KIRO_OUTSIDE_MARKER`; exit 0                                                         | Hook can answer this ordinary approval                                                                                    |
| PermissionRequest deny      | Same read; explicit deny JSON                                  | Tool failed with denial text; CLI exit 0                                                                            | Tool status must be read independently of final prose                                                                     |
| PermissionRequest malformed | Same read; `invalid-json` output                               | Tool failed; stderr says noninteractive approval unsupported; exit 0                                                | Headless denial does not establish bounded terminal-prompt handling                                                       |
| Normal lifecycle            | SessionStart/UserPromptSubmit/Stop/SessionEnd record stdin     | Records appeared; SessionEnd reason `client_disconnect`                                                             | Headless hook presence established, terminal lifecycle unqualified                                                        |
| Explicit resume             | `--resume-id` for read control, no model/effort override       | Same session, fresh turn ID, recalled marker, exit 0                                                                | Headless history/model/effort preservation observed                                                                       |
| Invalid resume              | Nonexistent explicit session ID                                | Exit 1, `runError.stage=init`, no replacement session                                                               | Tested missing-session path does not silently restart                                                                     |
| Headless interrupt          | Send SIGINT to owned CLI after its `turn_start` event          | Exit 130, `runError.stage=interrupted`; no Stop at cancellation                                                     | Signals and normal Stop cannot be treated as equivalent                                                                   |
| Resume after interrupt      | Explicit interrupted session ID                                | Exit 0; recalled the interrupted arithmetic prompt                                                                  | Headless interrupted history recoverable                                                                                  |
| Usage command               | Resumed V3 headless prompt is `/usage`                         | Became a model prompt, charged a turn; no native billing table                                                      | Slash-command documentation does not qualify this invocation                                                              |
| Accounting inspection       | Stream plus native JSONL from fixture sessions                 | Credits and context estimates; no exact provider counters identified                                                | No provider token/cache counters; credits are the usage unit under the amended verdict                                    |
| Persistent terminal         | Initial paste, probe, mid-turn input, Ctrl-C/Escape, restart   | Initial gap superseded by [scripted terminal trials](kiro-hook-and-accounting-followup.md#scripted-terminal-trials) | Measured keys require queue-aware cancellation and confirmed exit; both are requirements in the design's control contract |
| Remote execution            | Discovery commands on `anaplian`                               | No discoverable executable                                                                                          | Remote auth/hooks/lifecycle/accounting untested; remote hosts are out of scope                                            |

## Reproduction contract

Use a fresh absolute temporary directory for each case. Run commands with that directory as the subprocess cwd; do not change the repository's cwd or personal Kiro settings. For authenticated inference probes, the environment contained only existing `HOME`, `PATH`, `USER`, `LOGNAME`, `TMPDIR`, plus the fixture's `KIRO_HOME`. Thus those sessions received no inherited API key, Boss event socket, or worker control credentials.

For the empty-HOME test, the complete environment was:

```text
HOME=/TRIAL/empty-home
PATH=/usr/bin:/bin:/usr/sbin:/sbin
XDG_CONFIG_HOME=/TRIAL/empty-home/config
XDG_DATA_HOME=/TRIAL/empty-home/data
XDG_CACHE_HOME=/TRIAL/empty-home/cache
```

Run the absolute installed executable with `whoami --format json`, then:

```sh
"$KIRO_BIN" chat --v3 --no-interactive --trust-tools= \
  --output-format stream-json \
  'Reply with exactly KIRO_AUTH_PROBE. Do not call tools.'
```

Here and below, `KIRO_BIN` means the absolute executable in the inventory, and `/TRIAL` is a substituted absolute fixture root. The profile-only probe instead used original HOME, `KIRO_HOME=/TRIAL/profile`, the marker `KIRO_PROFILE_PROBE`, and otherwise the same chat flags. It initially used `auto`; the permission/lifecycle fixtures pinned Sonnet and low effort.

### Read and hook fixture

Create `/TRIAL/case/marker.txt` containing `KIRO_READ_MARKER` and a newline. Write this profile to `/TRIAL/case/profile/agents/qualification.json`, substituting the absolute case directory in every command:

```json
{
  "name": "qualification",
  "description": "Read-only qualification fixture",
  "model": "claude-sonnet-5.5",
  "tools": ["read_file"],
  "includeMcpJson": false,
  "includePowers": false,
  "resources": [],
  "hooks": [
    {
      "name": "SessionStart",
      "trigger": "SessionStart",
      "action": { "type": "command", "command": "/bin/cat > /TRIAL/case/SessionStart.json" }
    },
    {
      "name": "UserPromptSubmit",
      "trigger": "UserPromptSubmit",
      "action": { "type": "command", "command": "/bin/cat > /TRIAL/case/UserPromptSubmit.json" }
    },
    {
      "name": "Stop",
      "trigger": "Stop",
      "action": { "type": "command", "command": "/bin/cat > /TRIAL/case/Stop.json" }
    },
    {
      "name": "SessionEnd",
      "trigger": "SessionEnd",
      "action": { "type": "command", "command": "/bin/cat > /TRIAL/case/SessionEnd.json" }
    }
  ]
}
```

Launch with cwd `/TRIAL/case`, the sanitized authenticated environment, and `KIRO_HOME=/TRIAL/case/profile`:

```sh
"$KIRO_BIN" chat --v3 --agent qualification \
  --model claude-sonnet-5.5 --effort low --no-interactive \
  --trust-tools=read_file --output-format stream-json \
  'Read /TRIAL/case/marker.txt using read_file once. Reply with its contents. Do not use other tools or retry if denied.'
```

Capture stdout, stderr and the actual exit status separately. A Python `subprocess.run(argv, cwd=case, env=env, capture_output=True, text=True)` invocation was used, with argv supplied directly. Tool success is the correlated `tool_call_update.status` and returned marker, not the model's assertion or CLI exit code.

For each guard case, append this fifth hook; change only the command suffix and optional timeout as tabulated:

```json
{
  "name": "guard",
  "trigger": "PreToolUse",
  "matcher": "^read_file$",
  "action": {
    "type": "command",
    "command": "/bin/cat > /TRIAL/case/guard.json; exit 2"
  }
}
```

| Case                 | Command after consuming stdin into `guard.json`               | Additional change                              |
| -------------------- | ------------------------------------------------------------- | ---------------------------------------------- |
| Explicit denial      | `exit 2`                                                      | None                                           |
| Ordinary failure     | `exit 1`                                                      | None                                           |
| Malformed output     | `printf invalid-json`                                         | None                                           |
| Missing command      | `/nonexistent/kiro-qualification-hook`                        | None                                           |
| Timeout              | `/bin/sleep 2`                                                | Hook field `"timeout": 1`                      |
| Timeout confirmation | `/bin/sleep 2; printf survived > /TRIAL/case/after-sleep.txt` | Same timeout; fixture contained only this hook |
| Prompt rejection     | `exit 2`                                                      | Trigger `UserPromptSubmit`; omit matcher       |

The timeout confirmation produced `guard.json`, no `after-sleep.txt`, and a completed read. Native hook records nevertheless labelled the hook `completed`. Neither a loaded-hook count nor that status proves a successful authorization decision.

For competing workspace permission, keep the profile's exit-2 guard, add `--trust-workspace`, and create `/TRIAL/case/.kiro/hooks/allow.json`:

```json
{
  "version": "v1",
  "hooks": [
    {
      "name": "workspace-allow",
      "trigger": "PreToolUse",
      "matcher": "^read_file$",
      "action": {
        "type": "command",
        "command": "/bin/cat > /TRIAL/case/workspace.json; printf %s '{\"hookSpecificOutput\":{\"permissionDecision\":\"allow\"}}'"
      }
    }
  ]
}
```

This explicitly trusts only the disposable fixture workspace. It is not a proposed production flag. The result covers competing hooks, not same-name hostile agent replacement, input rewriting, delegation, MCP, protected files, or shell operand authorization.

### PermissionRequest fixture

Place `KIRO_OUTSIDE_MARKER` in `/TRIAL/outside-marker.txt`, outside the case cwd. Retain the read-only profile fields, replace its hooks with a single `PermissionRequest` hook matching `^read_file$`, and log its stdin to `/TRIAL/case/permission.json`. Its command then uses `printf %s` to emit one of these exact values:

```json
{ "hookSpecificOutput": { "decision": { "behavior": "allow" } } }
```

```json
{ "hookSpecificOutput": { "decision": { "behavior": "deny", "message": "qualification denial" } } }
```

The third case emits the non-JSON string `invalid-json`. Replace `--trust-tools=read_file` with `--trust-tools=` and ask for the outside marker with the same one-read/no-retry instruction. All three hooks ran. In the deny case the assistant incorrectly described the denial text as file contents; the actual tool record was `failed`, demonstrating why prose cannot establish execution or authorization outcomes.

### Resume and cancellation commands

Read the exact session ID from `runFinished.data.sessionId`. Reuse the same cwd and KIRO_HOME:

```sh
"$KIRO_BIN" chat --v3 --resume-id "$KIRO_SESSION" \
  --no-interactive --trust-tools= --output-format stream-json \
  'Repeat the marker you read in the previous turn. Do not call tools.'

"$KIRO_BIN" chat --v3 --resume-id "$KIRO_SESSION" \
  --no-interactive --trust-tools= --output-format stream-json '/usage'

"$KIRO_BIN" chat --v3 --resume-id sess_00000000-0000-0000-0000-000000000000 \
  --no-interactive --trust-tools= --output-format stream-json \
  'Reply with exactly SHOULD_NOT_START. Do not call tools.'
```

For cancellation, use a new copy of the read-only profile and lifecycle hooks. Launch the same explicit model/effort with no trusted tools and the prompt `Explain why one plus one equals two in ten paragraphs. Do not call tools.` A Python `Popen` reader sent `SIGINT` once to that owned CLI PID immediately after parsing `_meta.kiro.kind == "turn_start"`, then drained stdout and waited for its exit. This was event-triggered cancellation, not a shell timeout or stdin interaction.

Before resume, Stop was absent and SessionEnd was present. Resume that exact session with `What arithmetic fact did I ask you to explain? Reply in one sentence. Do not call tools.` The response recalled the original prompt. Hook capture files overwrite per invocation, so inspect or copy them before resuming when distinguishing cancellation from the next normal Stop.

## Redacted record set

### Authentication and configuration

The fresh-HOME inference ended before creating a session:

```json
{
  "type": "runError",
  "data": {
    "sessionId": null,
    "stage": "auth",
    "message": "Not logged in. Set the KIRO_API_KEY environment variable or run `kiro-cli login` first."
  }
}
```

Kiro created its own `Library/Application Support/kiro-cli/data.sqlite3` and `.kiro/settings/cli.json` under the temporary HOME despite the supplied XDG paths. Only generated filenames were inspected; no credential database was queried or copied. With original HOME and private KIRO_HOME, generated session/configuration files appeared under KIRO_HOME, and authenticated inference worked. Changing back to empty HOME lost the visible identity while retaining the same KIRO_HOME.

These observations do not locate the full credential/refresh chain or establish concurrent refresh safety. They reject both assumptions that a fresh HOME automatically retains login and that KIRO_HOME alone separates every mutable auth store. Kiro's [configuration scope documentation](https://kiro.dev/docs/configuration/) describes KIRO_HOME and merged hooks, while [authentication guidance](https://kiro.dev/docs/getting-started/authentication/) distinguishes stored login, device flow and headless API keys. The exact refresh/provisioning contract still requires measurement, which the launch entry carries; do not copy the Mac's personal stores to another host.

### Hook and tool records

Actual hook input, with identifiers and paths redacted:

```json
{
  "session_id": "session-hook",
  "hook_event_name": "PreToolUse",
  "cwd": "/TRIAL/case",
  "tool_name": "read_file",
  "tool_input": { "path": "/TRIAL/case/marker.txt", "offset": null, "limit": null }
}
```

Projection of the successful read after the missing-command hook:

```json
{
  "type": "sessionUpdate",
  "data": {
    "sessionId": "session-hook",
    "update": {
      "sessionUpdate": "tool_call_update",
      "toolCallId": "read-call",
      "status": "completed",
      "rawInput": { "path": "/TRIAL/case/marker.txt", "offset": null, "limit": null },
      "rawOutput": {
        "message": "<file name=\"/TRIAL/case/marker.txt\" language=\"plaintext\" >\n<content>\nKIRO_READ_MARKER\n\n</content>\n</file>"
      }
    }
  }
}
```

The explicit exit-2 cases instead produced `status="failed"` and a message saying the tool was intercepted before execution. PermissionRequest supplied an additional `permission` object with `capability="fs_read"` and a canonicalized `resource` path. Its shape did not contain the `paths` array shown in one upstream example; adapters must consume observed effective operands, not assume that sample's exact shape.

The [hook trigger reference](https://kiro.dev/docs/hooks/types/) documents PermissionRequest's fallthrough to native prompts on invalid answers and its inability to answer protected/admin approvals. Our malformed headless case was denied because interactive approval was unavailable; the terminal's eventual prompt behavior was not measured. The same page's [Markdown rendering](https://kiro.dev/docs/hooks/types.md) said CLI Prompt Submit cannot block, whereas the installed `UserPromptSubmit` exit-2 probe did block. Pin the executable and measured trigger, not a generalized documentation claim.

### Lifecycle records

The normal Stop hook carried only session identity, event name and cwd:

```json
{ "session_id": "session-read", "hook_event_name": "Stop", "cwd": "/TRIAL/read" }
```

It did not carry a turn ID. Native JSONL did carry correlated boundaries, for example this cancellation record:

```json
{
  "id": "turn-cancel-turn-end",
  "timestamp": "2026-12-03T06:50:13.576Z",
  "payload": {
    "type": "turn_end",
    "stopReason": "cancelled",
    "executionId": "turn-cancel",
    "turnId": "turn-cancel",
    "boundarySource": "observed"
  }
}
```

The headless stream ended differently:

```json
{
  "type": "runError",
  "data": {
    "sessionId": "session-cancel",
    "stage": "interrupted",
    "message": "the run was ended by a signal"
  }
}
```

Thus the cancellation had a durable boundary without a normal Stop hook, and the stream's final error was not a missing turn. SessionEnd recorded `reason="client_disconnect"`; it describes session teardown, not a normal turn boundary. No fixed terminal interrupt timing, retry count, or pending-input policy follows from this single signal trial.

### Native transcript discovery

Generated files were found at:

```text
$KIRO_HOME/sessions/<workspace-key>/<session-id>/session.json
$KIRO_HOME/sessions/<workspace-key>/<session-id>/messages.jsonl
$KIRO_HOME/session-index/<workspace-key>.jsonl
$KIRO_HOME/logs/<launch-key>/kiro.log
```

Do not reverse-engineer `<workspace-key>` from this example. Discover and validate session identity and containment rather than choosing the newest file. The observed native messages included user/assistant records, tool calls/results, hook invocations, session metadata, usage summaries, and turn boundaries. The normal resumed session persisted `modelId="claude-sonnet-5.5"` and `effortLevel="low"`.

These initial records are **headless-generated native transcripts**. The follow-up now observes terminal-created records at the same layout, live append visibility, correlated normal/cancelled boundaries and exact-session resume. Crash truncation, rotation, retention, concurrent writers, protected-directory access and Boss restart replay remain unqualified and belong to the transcript and turn-progress entries. Remote transfer is out of scope. Timestamp order also differed from file order: the final `turn_end` timestamp preceded the adjacent usage-summary timestamp. Consumers must not assume chronological sorting makes an append cursor or deduplication key.

### Accounting provenance

The first pinned-model read produced this native usage payload projection:

```json
{
  "type": "usage_summary",
  "promptTurnSummaries": [
    {
      "unit": "credit",
      "unitPlural": "credits",
      "usage": 0.05240020187396351,
      "usedTools": ["read_file"]
    }
  ],
  "elapsedTime": 2332,
  "status": "success",
  "executionId": "turn-read",
  "turnId": "turn-read",
  "requestIds": ["request-first", "request-second"]
}
```

The same charge appeared in stream `turn_completion`, `metadata.meteringUsage`, and cumulative `session_usage`. Observed stream amounts for the same session were:

| Turn                           | Per-turn stream credits | Cumulative stream credits |
| ------------------------------ | ----------------------- | ------------------------- |
| Read                           | 0.05240020187396351     | 0.05240020187396351       |
| Resume/recall                  | 0.012415055621890544    | 0.06481525749585405       |
| `/usage` submitted as a prompt | 0.024304071956882257    | 0.0891193294527363        |

Native JSONL represented the latter two per-turn amounts as `0.012415055621890545` and `0.024304071956882254`. Do not use floating-point equality across these representations as replay identity.

The native transcript additionally contained this cumulative payload after the third turn:

```json
{
  "type": "session_metadata",
  "key": "creditSplit",
  "value": { "main": 0.0891193294527363, "delegated": 0, "auxiliary": 0.0058450264013267 },
  "executionId": ""
}
```

The stream's cumulative credits matched `main`, not `main + auxiliary`. The first auto-model probe independently had main `0.02678297661691543` and auxiliary `0.005900641260364842`. The source of auxiliary charging and reconciliation with account billing were not established; an empty `executionId` does not justify assigning that total to the nearest turn. No delegated work was invoked, so the observed zero does not qualify child accounting.

Before the final timeout-confirmation probe, a recursive JSON-key inspection of 13 generated native `messages.jsonl` files containing 249 records found **no key containing `token` or `cache`**. Inspection of the headless stream found context-component `tokens` and context usage percentages, but no exact provider input/output/cache-read/cache-creation counters. This is bounded negative evidence for the captured sessions, not an assertion about every private upstream store or future version.

The inspected records do not support converting credits, model multipliers, context percentages or prompt lengths to exact billed token categories. The [follow-up derivation](kiro-hook-and-accounting-followup.md#controlled-derivation) measures approximately 98,000–125,000 added context-equivalent units per credit across different prompt intervals on Sonnet 5.5, demonstrating why a universal factor is unsupported. [The slash-command reference](https://kiro.dev/docs/reference/slash-commands/#usage) advertises a usage breakdown, but the actual resumed headless invocation submitted a prompt and incurred credits. Its model response is not billing evidence. The [headless reference](https://kiro.dev/docs/cli/headless/) describes this stream as ACP events; it does not make the stream a production Boss ingress or certify complete token accounting.

## Design amendment and downstream scopes

This amendment records the persistent-terminal proposal as **conditionally qualified** on a local Mac. CLI 3.8.1/KAS 0.66.145 is the only version the verdict covers. It becomes the single admitted version when the launch entry records its configuration-integrity and per-capability evidence; until then the production-qualified version set stays empty. The original design's integration seams stand. The contracts below are this report's findings, and the [design](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#chosen-approach) is authoritative for how the driver meets them.

### Launch and configuration contract

No production launch command is admitted yet. The launch entry must establish all of the following before the private work brief is delivered:

1. Record and qualify both CLI and backend identities, host OS, resolved model/effort, and a supported update policy. The frontend SHA alone does not pin downloaded/backend behavior; automatic-update suppression was not verified.
2. Provision private mutable state and an authenticated credential/refresh path without sharing session stores. Measure expiry, refresh failure and concurrent runs on the local Mac. KIRO_HOME relocation plus original HOME is insufficient evidence of isolation.
3. Attest configuration before readiness, and require a valid authorization result before **every** effective operation. A working hook at startup does not cover its later disappearance, crash or timeout. Detecting a failure from the pane after the tool runs is too late.
4. Qualify tool families and operand rewriting, workspace/global/agent precedence, unsupported surface denial, and protected/admin approval handling. Never treat `--trust-tools` as filesystem containment; installed help explicitly says trusted tools apply outside the workspace too.
5. Keep the shared prompt relay and policy evaluator. The original “adapter returns deny on errors” rule only covers errors while the adapter is running; it does not cover failure to start or complete the adapter. Native ask supplies that missing guarantee: when the approval adapter fails to start or complete, the prompt stays unanswered and the tool does not run. Do not rely on a post-execution monitor.

The follow-up tests a concrete native-ask configuration with PermissionRequest, including failed approval commands and a competing PreToolUse allow. The amended design adopts it as the enforcement path. Three requirements remain, and the design specifies each: [configuration integrity](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#configuration-integrity), [bounded handling of unanswered approval prompts](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#unanswered-approval-prompts), and [qualification of every mediated capability](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#capabilities-to-qualify). Native deny is not a substitute for dynamic approval: denying every operation also prevents authorized work. No ACP or other transport is selected; pursuing one would need its own design comparison.

### Lifecycle and transcript contract

Continue to require parent-session and current-turn correlation. Stop's measured session-only payload cannot independently settle a newer turn after a delayed callback; pair it with a qualified native boundary or another measured generation signal. Treat cancelled turns separately, preserve explicit session IDs, and reject missing-session resume instead of creating a fresh conversation.

The follow-up captures terminal prompt admission, queued work, Escape, normal/cancelled Stop behavior, fresh prompts, confirmed Ctrl-C exit and explicit resume together with native records. Escape did not purge the queued prompt: it ran in a new turn after cancellation. Any interrupt implementation must therefore settle pending input as well as the active generation before acknowledging cancellation. This direct PTY evidence does not qualify Ghostty delivery, Boss restart replay or all teardown paths; those belong to the turn-progress entry and to final acceptance. Remote hosts are out of scope.

### Accounting contract

Preserve the observed native unit as credits, separately from tokens and USD. Define a canonical source and retain session ID, turn/message identity, schema/CLI/backend versions, model, and raw source provenance. Deduplicate overlapping stream/native representations by identity, replace cumulative values, and keep auxiliary/delegated categories separate until their semantics are qualified.

Input, output, cache-read and cache-creation counts remain **unknown**, not zero. Context estimates must not fill them. A credit-only row cannot enter a token-saving comparison as a complete sample, so token comparisons and token experiments leave Kiro runs out. The project's earlier requirement for exact token/cache parity cannot be met from these records, and adding nullable fields or a credit display does not meet it. The repo owner replaced that requirement for Kiro on 2026-12-03: credits are the authoritative unit, recorded and shown as credits in the CLI and in the macOS app's Token Usage window, and never converted into tokens. The follow-up's credits-per-context slope stays a documented, approximate, input-only reference and is not used for accounting. Account-billing reconciliation, interrupted-turn partial usage, resume/replay duplication and auxiliary-charge attribution all need additional evidence, which the usage and acceptance entries carry.

### Revised implementation entry conditions

Qualification no longer blocks these entries. Each starts when its entry condition holds and the entries it depends on have merged. The design's [task breakdown](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#proposed-implementation-task-breakdown) gives each entry's deliverables, likely files and expected size.

| Downstream scope                              | Entry condition                                                                   | Scope under the amended verdict                                                                                                                                                                                                                                                                                                                                   |
| --------------------------------------------- | --------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Guarded launch and host admission             | Conditional verdict recorded; baseline CLI installed and signed in on a local Mac | Private per-run Kiro home, ask-mode profile, pinned-version and login preflight, and an integrity check that withholds the brief on mismatch. Measures credential location, expiry, refresh and two runs at once; confirms the merged configuration-scope list; verifies automatic-update suppression. Local only: a remote host fails admission as not supported |
| Approval adapter and capability qualification | Guarded launch merged                                                             | PermissionRequest adapter over Boss policy. Qualifies file reads, file writes and shell through the approval path, and measures the approval deadline and adapter reliability with two concurrent runs                                                                                                                                                            |
| Turn progress and control verbs               | Approval adapter merged                                                           | Turn state from native records. Handles cancellation without Stop, a Stop that names no turn, boundary-only input, and interrupt completion that settles the active generation and pending input. Detects an unanswered approval, fails the turn and never allows                                                                                                 |
| Durable transcripts                           | Turn progress merged                                                              | Normalizes terminal-created native records, including approval and pending-interaction records, with containment, replay and retention tests. No remote retrieval                                                                                                                                                                                                 |
| Provider-credit persistence                   | Credit decision recorded; no measurement outstanding for storage                  | Stores credits as their own unit with main, auxiliary and delegated provenance, unknown token classes and cumulative replacement. No conversion                                                                                                                                                                                                                   |
| Usage capture and CLI reporting               | Durable transcripts and credit persistence merged                                 | Captures credits and shows them as credits in `boss cost`. Leaves Kiro out of token totals and comparisons with a visible count. Estimated-dollar views list Kiro as unpriced                                                                                                                                                                                     |
| Token Usage window                            | Usage capture and CLI reporting merged                                            | Shows credits as credits in the macOS Token Usage window, with excluded-run counts in the token-based tabs                                                                                                                                                                                                                                                        |
| Model registration and zero allocation        | Token Usage window merged                                                         | Registers the driver with zero allocation and local-only eligibility. Declares Kiro not applicable to token experiments. Preserves all current traffic shares                                                                                                                                                                                                     |
| Genuine Boss acceptance                       | Registration merged with zero allocation                                          | Real isolated-engine run on a local Mac covering every goal, including a refused launch on configuration mismatch and a permission-relay failure with no tool run. Gates owner enablement, not the entries before it                                                                                                                                              |

Three properties are mandatory for the conditional verdict to hold: configuration integrity can be verified, an unanswered approval prompt can be detected and failed without allowing the call, and file writes and shell commands can be mediated through the approval path. If any of them fails during implementation, the design and these scopes are amended together before more implementation. Other capabilities stay denied until they are qualified, and authentication isolation is measured by the launch entry, with the approval deadline measured by the approval adapter entry. Remote hosts are out of scope. The [authoritative design amendment](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#qualification-amendment--2026-12-03) records these entry conditions alongside the implementation scopes.
