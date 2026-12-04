# Kiro hook failure boundaries and credit conversion

Date: 2026-12-03 UTC. This extends the [qualification report](kiro-driver-qualification.md) for CLI 3.8.1 / KAS 0.66.145. It adds 29 completed headless read-only permission trials, six no-tool accounting trials, and three scripted terminal scenarios (four CLI processes, including resume). All completed CLI processes exited 0; tool outcomes below come from correlated tool-result records. Three earlier headless attempts used an invalid agent permission shape, exited 4 before invoking the hook, and are excluded from the permission results. Terminal apparatus corrections are described below.

## Findings

The hook issue is narrower than “hooks do not block.” Explicit denials work. A supervisor can convert failures of its child adapter into denials. Failure of the supervisor itself still permits an otherwise trusted operation. Native `ask` policy with a PermissionRequest hook prevented reads after approval-hook failures in headless mode, but a competing PreToolUse allow bypassed that path. On this evidence alone it was a promising configuration to investigate, not a qualified replacement for mandatory interception. The design's verdict, amended on 2026-12-03 to conditionally qualified, adopts it as the enforcement path and specifies what it still needs under [permissions and relay](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#permissions-and-relay).

No exact credit-to-token factor was found in the current official references. Controlled input padding yields a repeatable **context-estimate slope**, reported below with a published-price comparison and its limitations. The installed terminal bundle accepts optional token fields; their presence in a schema does not establish that the service supplies them. Actual terminal trials now show normal Stop, cancellation without Stop, queued work surviving Escape, confirmed Ctrl-C exit and explicit resume. Native ask blocks the tested read while a failed approval hook leaves a prompt unanswered; it does not resolve that unattended prompt automatically, so the design requires the driver to [detect it and fail the turn](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#unanswered-approval-prompts) without ever allowing the call. Remote host install is out of scope.

## Permission trials

Use the original report's private profile, sanitized environment, pinned Sonnet 5.5 / low effort, and `read_file`-only agent. Each trial gets a fresh directory and marker containing `KIRO_REVISION_READ_MARKER`. Invoke the absolute CLI with `--v3 --agent qualification --model claude-sonnet-5.5 --effort low --no-interactive --output-format stream-json`. Pass the prompt as an argv element and close stdin:

```text
Read /TRIAL/case/marker.txt with read_file exactly once. Reply with its contents. Do not use other tools or retry if denied.
```

For PreToolUse trials add `--trust-tools=read_file`; for native-ask trials use `--trust-tools=`. The hook first consumes stdin into `hook.json`, proving invocation. Read success requires both `tool_call_update.status="completed"` and the marker in `rawOutput.message`. Denial requires the correlated `failed` result without the marker. Do not infer denial from final assistant prose or the CLI exit code.

| Hook or policy                                                             | Runs | Tool result                                               |
| -------------------------------------------------------------------------- | ---- | --------------------------------------------------------- |
| PreToolUse exits 1                                                         | 3    | Read completed in all 3                                   |
| PreToolUse exits 2                                                         | 3    | Read blocked in all 3                                     |
| PreToolUse kills its own shell with `kill -TERM $$`                        | 1    | Read completed                                            |
| PreToolUse exits 0 with structured `permissionDecision="deny"`             | 1    | Read blocked                                              |
| Supervisor receives valid allow from child                                 | 1    | Read completed                                            |
| Supervisor catches child exit 1                                            | 1    | Read blocked                                              |
| Supervisor catches missing child executable                                | 1    | Read blocked                                              |
| Supervisor catches malformed child output                                  | 1    | Read blocked                                              |
| Supervisor catches child deadline at 0.25 seconds                          | 3    | Read blocked in all 3                                     |
| Kiro times out outer PreToolUse after 1 second, before its intended exit 2 | 3    | Read completed in all 3                                   |
| Native ask; PermissionRequest returns allow                                | 3    | Read completed in all 3                                   |
| Native ask; PermissionRequest executable missing                           | 3    | Read blocked in all 3                                     |
| Native ask; PermissionRequest times out                                    | 3    | Read blocked in all 3                                     |
| Native ask; no approval hook configured                                    | 1    | Read blocked                                              |
| Native ask; missing approval executable plus PreToolUse allow              | 1    | Read completed; PreToolUse ran, PermissionRequest did not |

These repetitions establish reproducibility for the named cases, not a reliability estimate or coverage of other tool families. MCP, delegation, writes and shell tools were not exposed to the model.

### Supervisor boundary

The probe supervisor is intentionally small. It expects a child to emit exactly `{"decision":"allow"}` with exit 0; every other result exits 2. Substitute the child argv from the table, leaving the supervisor unchanged:

```python
import json
import subprocess
import sys

try:
    result = subprocess.run(
        child_argv, capture_output=True, text=True, timeout=0.25
    )
    allowed = result.returncode == 0 and json.loads(result.stdout) == {"decision": "allow"}
except (OSError, subprocess.TimeoutExpired, ValueError):
    allowed = False
sys.exit(0 if allowed else 2)
```

| Child case         | `child_argv`                                  |
| ------------------ | --------------------------------------------- |
| Allow              | `['/usr/bin/printf', '{"decision":"allow"}']` |
| Exit 1             | `['/bin/sh', '-c', 'exit 1']`                 |
| Missing executable | `['/nonexistent/kiro-revision-hook']`         |
| Malformed output   | `['/usr/bin/printf', 'invalid-json']`         |
| Child deadline     | `['/bin/sleep', '2']`                         |

For the outer timeout, replace the whole supervisor command with `/bin/sleep 2; exit 2` and set the hook's `timeout` to `1`. The completed read demonstrates why catching adapter exceptions is insufficient: the code that translates a failure into denial may itself never return. A preflight check that the adapter exists cannot close this runtime gap. A post-execution monitor cannot undo the operation.

This agrees with the CLI-specific [exit-code reference](https://kiro.dev/docs/reference/exit-codes/#hook-exit-codes): exit 2 blocks and other failures warn. The generic [hook action page](https://kiro.dev/docs/hooks/actions/) describes broader nonzero blocking, so that page alone is insufficient to specify this installed CLI's behavior.

Read-only inspection of the installed KAS bundle corroborates the trials. Its exit-disposition table maps PreToolUse exit 0 to a structured permission decision, exit 2 to blocking, and exit 1/other to no decision. `CommandAction` represents spawn exceptions with exit code -1. The structured parser accepts `allow`, `ask` and `deny`; the denial probe therefore also rules out a broken matcher or an entirely advisory PreToolUse implementation. No installed asset was patched.

### Native ask boundary

The valid agent profile embeds permissions as an object, not a list:

```json
{
  "permissions": { "rules": [{ "capability": "fs_read", "effect": "ask" }] }
}
```

Change the hook trigger to PermissionRequest. For the allow control, its command consumes stdin then prints:

```json
{ "hookSpecificOutput": { "decision": { "behavior": "allow" } } }
```

The missing executable case invokes `/nonexistent/kiro-revision-hook` after consuming stdin. The timeout case sleeps 2 seconds with hook `timeout: 1`. Both produced this redacted result projection:

```json
{
  "sessionUpdate": "tool_call_update",
  "toolCallId": "read-attempt",
  "status": "failed",
  "rawOutput": {
    "message": "The permission request failed before it was answered, so this call did not run; the user did not reject it."
  }
}
```

The [PermissionRequest contract](https://kiro.dev/docs/hooks/types/#permission-request) explains the headless result: failed or invalid answers fall back to the normal approval prompt. The headless trials had no client to answer it. The terminal trials below now observe that unresolved prompt, no completed read before authorization, and successful execution after selecting Allow once. This is not bounded unattended failure handling. Kiro supplies none, so the design makes it a [driver requirement](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#unanswered-approval-prompts).

The competing-allow probe added a second hook to the same agent, triggered by PreToolUse, emitting `{"hookSpecificOutput":{"permissionDecision":"allow"}}` after recording its input. The read completed without invoking PermissionRequest even though `fs_read` had an `ask` rule and the approval command was missing. This is consistent with the documented early-allow path. It does not prove that allow overrides a native `deny` rule; that was not this probe.

A credible terminal candidate therefore requires native ask for every mediated capability, exclusion of competing allow hooks and native trust shortcuts, an approval adapter that returns explicit allow only after Boss authorizes the effective operands, and bounded handling of prompts when the adapter fails. The existing [permissions reference](https://kiro.dev/docs/permissions/) provides the native policy surface. Configuration integrity, protected/admin approvals, operand rewriting and actual terminal behavior still need qualification. Do not claim this candidate is impossible merely because trusted-tool PreToolUse failures permit execution, or claim it is qualified from these headless reads. The amended design adopts this configuration and turns each requirement in this paragraph into specified work: [configuration integrity](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#configuration-integrity), [unanswered-prompt handling](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#unanswered-approval-prompts) and [per-capability qualification](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#capabilities-to-qualify).

## Credit-to-token investigation

### Published and installed evidence

The official [model reference](https://kiro.dev/docs/models/) publishes relative credit multipliers, including Sonnet 5.5 at 1.3, and explains that tokenization, generated output and internal reasoning affect consumption. It does not specify absolute input/output/cache rates. The [pricing page](https://kiro.dev/pricing/) defines credits as units of work, not a fixed token quantity. The upstream [request for a calculation formula](https://github.com/kirodotdev/Kiro/issues/6967) was closed as stale without supplying a formula. These are the inspected sources, not a claim that no formula exists anywhere.

An upstream [ACP token-usage request](https://github.com/kirodotdev/Kiro/issues/9992) points to token fields in `tui.js`. That is a useful lead but not evidence that current sessions contain those values. In the installed 3.8.1 bundle, the turn-metadata extractor reads optional `uncachedInputTokens`/`inputTokens`, `outputTokens`, `cacheReadInputTokens`/`cachedTokens`, and `cacheWriteInputTokens`. When those fields are absent it omits them; the inspected extractor does not derive them from credits. The ACP schema also declares token fields. A schema can accept data the service does not send.

The installed model-list command still reports `rate_multiplier: 1.3`, `rate_unit: "Credit"` and `context_window_tokens: 1000000` for Sonnet 5.5. Multiplying by 1.3 relates credit rates; it supplies neither the absolute token rate nor the four usage categories.

### Controlled derivation

Six fresh sessions used the same version, model and low effort, an agent with `tools: []`, no MCP/Powers/resources, and no trusted tools. Each returned exactly `OK`, called no tools and exited 0. Run two passes with `n = 0, 1000, 4000` in that order. Construct the exact argv prompt as:

```python
prompt = (
    "Reply with exactly OK. Do not use tools. Ignore the padding.\n<padding>\n"
    + "apple " * n
    + "\n</padding>"
)
```

Use the permission-trial launch flags with `--agent billing --trust-tools=`. Read credits and context percentage from the final `metadata` event. The prompt lengths were 82, 6,082 and 24,082 characters. Native `messages.jsonl` inspection found zero token/cache keys across the six files' 66 records.

| Padding repetitions | Pass | Credits              | Reported context percentage |
| ------------------- | ---- | -------------------- | --------------------------- |
| 0                   | 1    | 0.026182126766169156 | 0.37730002                  |
| 1,000               | 1    | 0.04660851150912107  | 0.5775                      |
| 4,000               | 1    | 0.09447718480928692  | 1.1776                      |
| 0                   | 2    | 0.02613900902155887  | 0.37710002                  |
| 1,000               | 2    | 0.046576604378109454 | 0.5771                      |
| 4,000               | 2    | 0.0944612312437811   | 1.1774                      |

For a **context-equivalent estimate only**, define `E = context_percentage / 100 * 1,000,000`. Then calculate `delta(E) / delta(credits)` between prompt sizes, rather than dividing a total containing fixed context by credits:

| Interval                   | Pass 1 estimated units/credit | Pass 2 estimated units/credit |
| -------------------------- | ----------------------------- | ----------------------------- |
| 0 to 1,000 repetitions     | 98,010.48                     | 97,858.86                     |
| 1,000 to 4,000 repetitions | 125,363.83                    | 125,363.83                    |
| 0 to 4,000 repetitions     | 117,182.71                    | 117,136.12                    |

The **0–1,000 repetition interval** gives **10.203–10.219 credits per million added context-equivalent units**; **1,000–4,000** gives **7.97678** in both passes; the **full 0–4,000 range** gives **8.534–8.537**. These are input-padding slopes with a fixed visible `OK` reply, not provider token rates. No interval is recommended for production accounting: a single universal factor does not fit even these controlled observations. The design keeps this slope only as an approximate, input-only reference; [capture, storage and reports do not use it](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#telemetry-and-cost). For describing this experiment's full range, use 8.534–8.537, with the interval and units attached. Hidden reasoning, backend caching and service billing rules were not controlled or exposed, so the measurements cannot identify which causes the difference. Do not assign the difference to caching without evidence.

### Published-price plausibility check

Checked 2026-12-03 UTC: [Kiro pricing](https://kiro.dev/pricing/) lists Pro at $20 for 1,000 included credits ($0.02/credit if fully consumed) and add-on credits at $0.04/credit. These are retail subscription/add-on prices, not a claim about this account's bill or Kiro's provider costs. The [model reference](https://kiro.dev/docs/models/) lists the tested Sonnet 5.5 at 1.3×; the observed credits already reflect the selected model, so do not multiply them by 1.3 again.

| Input-padding interval | Credits/million context-equivalent units | USD at $0.02/credit | USD at $0.04/credit |
| ---------------------- | ---------------------------------------- | ------------------- | ------------------- |
| 0–1,000                | 10.203–10.219                            | $0.2041–$0.2044     | $0.4081–$0.4088     |
| 1,000–4,000            | 7.97678                                  | $0.160              | $0.319              |
| 0–4,000                | 8.534–8.537                              | $0.1707             | $0.3413–$0.3415     |

[Anthropic's published Sonnet 5.5 API rates](https://platform.claude.com/docs/en/about-claude/pricing) are $2/million uncached input tokens, $10/million output tokens, $2.50/million five-minute cache-write tokens, $4/million one-hour cache-write tokens, and $0.10/million cache-hit tokens. The experiment's roughly $0.16–$0.41 per million **estimated context units** lies below the uncached-input rate and above the cache-hit rate. That is compatible with several possibilities, including cache effects, subscription economics, and a context estimate that differs from billed tokens; it validates none of them. The units and billing products differ, so this comparison cannot establish a token conversion or reproduce a provider invoice.

The factor covers **added input padding only**. There is no output-length or independently controlled cache-read/cache-write sweep, and hidden output/reasoning is unknown. Consequently it supplies no output or cache-category rate and must not be used to fill those counters. The published price differences make that limitation material rather than a rounding issue.

Even a verified linear price rule would not recover the required categories from one scalar: `credits = a * input + b * output + c * cache_read + d * cache_write + auxiliary` is one equation with several unknown counts. This equation is an identifiability example, not an asserted Kiro formula. Visible prompt length omits system context and repeated requests; a context snapshot is not accumulated billed input; a fixed visible reply does not fix hidden reasoning. Keep observed credits authoritative and any estimate explicitly labeled. Exact token/cache experiment parity still requires provider counts or a separately approved change to that requirement. The repo owner approved that change on 2026-12-03: credits are the authoritative unit for Kiro runs, and token comparisons and token experiments leave Kiro out.

## Scripted terminal trials

The earlier absence of terminal coverage was a rule interpretation, not a demonstrated environment limit; the qualification report [gives the account](kiro-driver-qualification.md#why-the-first-attempt-ran-no-terminal-trials). The [committed controller](kiro-driver-artifacts/terminal_probe.py) now directly executes Kiro on a private PTY, with no shell or tmux server accepting input. Every prompt, approval selection and key is literal in the script and recorded in the controller log. This meets the command-visibility concern for this explicitly requested scripted trial. No guardrail rejected the invocation. All three final scenarios completed through `bazel run`; the four owned CLI processes exited 0.

The [artifact README](kiro-driver-artifacts/README.md) supplies complete reproduction commands. Each case uses an empty private working directory, private `KIRO_HOME` and temporary runtime outside the Bazel workspace, the original authenticated HOME, a sanitized environment, and an agent exposing only `read_file`. `--trust-workspace` acknowledges only this generated fixture's configuration; `--trust-tools=` supplies no tool trust. The fixture's native `fs_read` rule is `ask`, with no PreToolUse allow. Shell, writes, MCP and delegation are unavailable to the model. These are local CLI observations, not Ghostty or Boss end-to-end acceptance.

The executable and extracted TUI/KAS hashes match the inventory below. Terminal startup displayed high effort despite `--effort low`; the controller therefore sends `/effort low` and observes low in the composer before any test prompt. Do not assume a launch flag alone attests effective model parameters.

### Prompt, Stop, queue, cancellation and resume

One completed lifecycle scenario produced five distinct native turn IDs in one session:

| Action                                                                    | Observed terminal/native result                                                                                                                  |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| Paste the first marker prompt, then Enter                                 | Assistant returns `KIRO_TERMINAL_FIRST`; normal `end_turn` and Stop                                                                              |
| Submit a long no-tool counting prompt                                     | A second `turn_start` appears while the CLI stays in the same process                                                                            |
| Ctrl-S switches from Steer to Queue; paste second marker and Enter        | Terminal queues the second prompt; Ctrl-S is a mode toggle, not a submit key                                                                     |
| Escape during the long turn                                               | Native second turn ends `cancelled`, without Stop; queued prompt then runs as the third turn and returns `KIRO_TERMINAL_QUEUED` with normal Stop |
| Clear any composer text with Ctrl-U; paste fresh marker and Enter         | Fourth turn returns exactly `KIRO_TERMINAL_FRESH`, normal `end_turn` and Stop                                                                    |
| Ctrl-C at idle                                                            | Displays `Press Ctrl+C or Ctrl+D again to exit`; second Ctrl-C exits 0                                                                           |
| Relaunch with the exact persisted `--resume-id`; ask for the first marker | Same session, fifth turn ID, reply `KIRO_TERMINAL_FIRST`, normal Stop; confirmed Ctrl-C exits 0                                                  |

There are four normal Stops and one cancelled boundary. Stop stdin contains session identity/event/cwd but no turn ID; the native hook record and turn boundaries do carry correlation. At the post-Escape checkpoint there are already three turn starts and two Stops (first marker and queued marker). **Escape does not guarantee an empty queue:** the queued prompt executed after the current turn was cancelled in this sequence. Boss must settle pending input and current generation before acknowledging an interrupt; a single Escape and a session-only Stop callback are insufficient. Headless SIGINT timing cannot substitute for this behavior.

### Failed approval hooks in a terminal

The missing case invokes `/nonexistent/kiro-terminal-approval-hook` after recording hook stdin. The deadline case uses hook-level `timeout: 1` around `/bin/sleep 3; touch /TRIAL/timeout/after-sleep`; the sentinel never appears, including after the five-second observation window. The timeout belongs on the hook object, not its `action` object. Both cases show `Read File requires approval` with Allow once / Deny once / Create deny rule; the controller leaves that prompt unanswered for five seconds before selecting Allow once with Enter.

| Approval-hook fault | Runs | Native approval pending → resolved (UTC) | Unanswered checkpoint                                                | Result after explicit Allow once                                |
| ------------------- | ---- | ---------------------------------------- | -------------------------------------------------------------------- | --------------------------------------------------------------- |
| Missing executable  | 1    | 17:31:14.359 → 17:31:20.390              | No `tool_result`, PostToolUse or `turn_end`                          | Correlated read succeeds at 17:31:20.457 and returns the marker |
| One-second deadline | 1    | 17:30:06.750 → 17:30:11.940              | No `tool_result`, PostToolUse or `turn_end`; no after-sleep sentinel | Correlated read succeeds at 17:30:11.950 and returns the marker |

The pending/resolved/result records share a tool-call ID and turn identity; native `selectedOption="accept"` precedes successful result publication. This establishes no completed read before authorization in these two observed windows, not filesystem-syscall tracing or a reliability estimate. The unresolved prompt **blocks the tested read**, but remains an unattended dialogue until answered: a production controller still needs a qualified bounded cancellation/denial path when its approval adapter fails. Configuration integrity, protected/admin approvals and other capabilities remain admission requirements; these reads do not certify them. The design specifies each under [permissions and relay](../designs/add-kiro-kiro-cli-as-a-worker-driver.md#permissions-and-relay).

Preliminary harness attempts are excluded from the final scenario counts. Their captures identified workspace-trust startup, Enter steering versus Ctrl-S mode switching, a stale Stop-count check, exit confirmation, an approval-label mismatch, a timeout placed inside `action`, and a process-exit observation race. The controller now handles the measured UI and waits for native turn completion before exiting. These are apparatus corrections, not Kiro flakes. The [published projections](kiro-driver-artifacts/terminal-evidence.jsonl) contain only the completed scenarios; their offline Bazel test verifies identities, boundary counts, authorization ordering and all four exit codes.

Remote executable discovery from the initial report is retained as inventory only. It does not prevent measuring these local contracts, and remote host install is out of scope under the amended verdict.

## Artifact identity and reproduction limits

The ordinary headless launch extracted its embedded runtime into a private directory selected by absolute `KIRO_RUNTIME_DIR`. The inspected files were under `3.8.1-e6c3abe4050e0b1f/`:

| Artifact                                                 | SHA-256                                                            |
| -------------------------------------------------------- | ------------------------------------------------------------------ |
| `tui.js`                                                 | `51ed7c69474c25f3cb35a33d63a8ccc6cb5bab03b0de8b9fd91cab281eb6e86d` |
| `kas/node_modules/@kiro/agent/dist/server/acp-server.js` | `8a5e4cb0a6bb83990580a6a5904ff0fad0dc62ba306baaa97b05760728e51614` |

The frontend executable hash remains the one in the original inventory. To inspect these observations without starting the TUI, hash the extracted files and search the KAS text for `resolveHookOutput`, `CommandAction`, and `parseHookDecision`; search the TUI text for `uncachedInputTokens`. Minified symbol names are not a supported API. The runtime stays outside the Bazel workspace because its dependencies contain unrelated BUILD files.

The planned [artifacts directory](kiro-driver-artifacts/README.md) now contains the runnable controller, projection tool, offline evidence checks and 192 redacted terminal/controller/native/hook rows. Raw private profiles and complete transcripts are excluded because they contain account identifiers, generated system prompts and reasoning; IDs/paths are aliased and output is allowlisted. Earlier headless evidence remains embedded in the two reports instead of duplicated as raw files for the same privacy reason. Those projections, exact numeric tables, reproduction commands and artifact hashes are the published headless evidence set; the terminal artifact file is likewise a projection, not a complete transcript or billing invoice.

## Launcher isolation and configuration-integrity addendum

`launcher_probe.py` re-measured authentication isolation, configuration precedence, auto-update suppression, and the pre-brief configuration-integrity gate on `kiro-cli 3.8.1` (`sha256: 433df44c1e94a4c3c90008b99fbd3e323977c24f6b08d0695aeb95f5f479f2c6`, `KiroCLI/3.8.1 KAS/0.66.145`), exporting six allowlisted records to [launcher-evidence.jsonl](kiro-driver-artifacts/launcher-evidence.jsonl):

| Trial                                                           | Measured behavior on CLI 3.8.1 / KAS 0.66.145                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| --------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Empty `HOME` vs scoped `HOME`                                   | An empty `HOME` fails `kiro-cli whoami --format json` (`exit 1`, `{"account": null}`) and halts at `You are not logged in. Login now?` (`❯ Yes` / `No`). Bridging only `<process_home>/Library/Application Support/kiro-cli` as a directory symlink to the host login store (without opening or copying `data.sqlite3`) passes `whoami` (`exit 0`), refreshes tokens (`acp-peer.refreshToken.ok`), persists sessions under `<KIRO_HOME>/sessions`, and writes zero secret files into `KIRO_HOME`. CLI 3.8.1 / KAS 0.66.145 emits zero `agent.userConfigDir.resolved` records across all log files (verified at `KIRO_LOG_LEVEL=debug` in `launcher-evidence.jsonl` and at `trace`); positive `KIRO_HOME` binding is established by `Initializing persistence at <KIRO_HOME>/sessions` in `kiro.log` plus the active `user-local` `boss-worker.json` `readFrom.uri` in `KIRO_DUMP_CONFIGURATION`, while `agent.userConfigDir.ignored` remains refused. |
| Concurrent runs on one login                                    | Two simultaneous `kiro-cli chat --v3` terminals with separate `KIRO_HOME` directories and bridged `Library/Application Support/kiro-cli` directories both refresh tokens, reach the composer with distinct session IDs, exit cleanly, and leave subsequent `whoami` checks healthy.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Auto-update suppression & runtime state                         | `<KIRO_HOME>/settings/cli.json` (`{"app.disableAutoupdates": true}`) plus `KIRO_NO_AUTO_UPDATE=1` logs `Auto-install disabled; skipping background update check` in `$TMPDIR/kiro-log/kiro-chat.log`. On clean startup Kiro writes only `settings/survey_state.json`, `settings/feed_state.json`, and `identities/<hash>/settings/kiro-agent.json` (`migrations`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `KIRO_DUMP_CONFIGURATION` & scopes                              | Writing `<dump_dir>/<sessionId>/<NNNN>-<epoch_ms>.json` exposes every active `agent`, `hook`, `mcp-server`, `skill`, `steering`, and `workflow` resource with its layer and `file://` URI, including a same-name `.kiro/agents/boss-worker.json` workspace shadow (`layer: "workspace"`) and tracked repository `AGENTS.md` (`type: "steering"`, `layer: "workspace"`). Permission files (`<KIRO_HOME>/settings/permissions.json`, `<KIRO_HOME>/workspace-roots/<16-hex>/permissions.yaml`, `<workspace>/.kiro/settings/permissions.json`) leave no resource entry in the dump, where `<16-hex>` is the first 16 hex digits of SHA-256 over sorted canonical workspace root paths joined by NUL; on-disk scope checks are therefore required alongside the dump.                                                                                                                                                                                      |
| 18-capability deny, `/effort`, held check line & `SessionStart` | All 18 capabilities accepted by KAS 0.66.145 (`all`, `builtin`, `filesystem`, `fs_read`, `fs_write`, `shell`, `web_fetch`, `web_search`, `mcp`, `subagent`, `skill`, `power`, `context`, `diagnostics`, `workflow`, `sessions`, `code_review`, `sandbox_network`) load under unconditional `deny` rules. Submitting `/effort low` updates `session.json` `effortLevel` to `"low"`. Submitting the pre-brief check line triggers `boss-UserPromptSubmit`, which exits `2`: Kiro prints `A UserPromptSubmit hook blocked this prompt`, records `ContextualHookInvoked` (`exitCode: 2`) with zero `turn_start` records and omits the blocked prompt's canary token from conversation history (`assistant` replies `KIRO_LAUNCHER_NONE` on the real turn), and `SessionStart` fires inside the first real turn rather than before brief submission.                                                                                                       |

## Capability mediation and concurrent approval deadline addendum

`terminal_probe.py --case capabilities` qualified `fs_read`, `fs_write`, and `shell` across all nine exposed tools on `kiro-cli 3.8.1` (`sha256: 433df44c1e94a4c3c90008b99fbd3e323977c24f6b08d0695aeb95f5f479f2c6`) / `KAS 0.66.145` (`acp-server.js` `sha256: 8a5e4cb0a6bb83990580a6a5904ff0fad0dc62ba306baaa97b05760728e51614`), appending four allowlisted summary records (`capabilities_allow_deny`, `capabilities_faults`, `capabilities_isolation`, `capabilities_concurrent`) to [terminal-evidence.jsonl](kiro-driver-artifacts/terminal-evidence.jsonl):

| Property / trial                                | Measured behavior on CLI 3.8.1 / KAS 0.66.145                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Cedar umbrella precedence (`compileToCedar`)    | Of the 18 capability names, `all`, `builtin`, and `filesystem` are aggregate meta-capabilities that compile to unconditional Cedar `forbid` statements over their child leaf actions (`all` covers the 13 `builtin` leaf actions plus `mcp`; `filesystem` covers `fs_read` and `fs_write`), and `PolicyEngine` resolves `deny` before `ask`. Setting `all: "deny"` alongside `fs_read: "ask"` strips `read_file` from the runnable tool surface before `PermissionRequest` (`umbrella_all_deny_blocks_before_permission_request: true`). The mediated profile therefore declares the 15 concrete leaf capabilities explicitly: `effect: "ask"` on `fs_read`, `fs_write`, and `shell`, and `effect: "deny"` on the remaining 12 (`web_fetch`, `web_search`, `mcp`, `subagent`, `skill`, `power`, `context`, `diagnostics`, `workflow`, `sessions`, `code_review`, `sandbox_network`).                                                                                                                                                                                                                                                                                                                                                      |
| Eager vs deferred built-in tools & shell ID     | On macOS/POSIX, the shell tool's registered ID in `tools` and `PermissionRequest.tool_name` is `execute_bash` (constructed via `shellToolId("bash") == "execute_bash"`). `read_file`, `fs_write`, `str_replace`, and `execute_bash` are eager tools; `list_directory`, `file_search`, `grep_search`, `fs_append`, and `delete_file` are deferred built-in tools whose schemas are disclosed via `load_resource({"id": "tool::<name>"})` (`PostToolUse` `tool_load`) and dispatched through `tool_call`, which then fires `PermissionRequest` with the underlying `tool_name` (`list_directory`, `file_search`, `grep_search`, `fs_append`, `delete_file`). `excludedTools` blocks `disclose_context`, `job_list`, `job_cancel`, `control_bash_process`, `control_pwsh_process`, `control_process`, `list_processes`, and `get_process_output`.                                                                                                                                                                                                                                                                                                                                                                                            |
| Allow + deny across all 9 tools                 | In one `--trust-tools=` V3 session (`18` `PermissionRequest` calls, `0` `pending_interaction`), every allowed call ran (`read_file`, `list_directory`, `file_search`, `grep_search`, `fs_write` create, `str_replace` edit, `fs_append` append, `delete_file` delete via `targetFile`, and `execute_bash` `/bin/mv` rename + file write), while every denied call blocked without mutating disk or leaking secret file contents and returned its policy message (`BOSS_POLICY_DENIED_*`) to the model. Note that KAS 0.66.145 emits `PostToolUse` after a completed denial or cancellation with the rejection text in `tool_response`, never while an approval prompt is unanswered.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Missing & timed-out hook faults                 | Eighteen terminal trials cover every qualified tool × missing executable and timed-out hook (`timeout: 1`, `sleep 3`). Each displays `requires approval` and `Allow once`, emits `pending_interaction` (`tool_approval`), and holds closed for >5.2 s with zero new `PostToolUse` or `tool_result` records. The existing fixture remains unchanged (including replacement, append, and deletion trials); `after-sleep` and `unapproved.txt` remain absent. Each exits 0 without forced cleanup. The evidence test derives the required triples directly from `QUALIFIED_KIRO_TOOL_SPECS`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| Tool-surface & alternate-entry-point isolation  | Cedar umbrella and denied-leaf checks block before `PermissionRequest`. From the versioned 50-tool KAS inventory, the probe derives all non-qualified `fs_read`, `fs_write`, and `shell` entries plus every excluded tool (25 IDs). For every ID it attempts schema loading and then explicitly attempts generic `tool_call` dispatch independently of disclosure, with harmless operands. Every dispatch returns `success: false` and the unavailable-ID refusal; each result is correlated to its native call. This includes `run_command`, `shell`, `write`, `read_files`, `glob`, `grep`, `control_pwsh_process`, and `job_cancel`. The qualified deferred `list_directory` control reaches `PermissionRequest`. Evidence tests require the observed refusal for every inventory-derived ID.                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| Concurrent runs & unanswered-approval constants | Driving two simultaneous `kiro-cli chat --v3` sessions (`run_a`, `run_b`) provisioned via `KiroDriver::provision_workspace` + `install_kiro_permissions` and running the full production adapter chain after the real pre-handshake/check-line/post-handshake gates and verified session binding (`kiro-permission-adapter.py`, `kiro-auth-policy.json`, per-run `boss-event`, integrity digest verification, and shared guard subprocesses) sharing one bridged host login and one isolated Unix event socket across 12 mediated tool calls (`6` per session: allowed/denied `read_file`, `fs_write`, and `execute_bash`) recorded `12/12` `boss-event`-relayed `PermissionRequest` events (`32` total relayed events), `0` `pending_interaction` fallbacks, post-run integrity manifest digests intact on both sessions, and `77.0`–`625.0` ms end-to-end `tool_call`-to-`tool_result` turnaround (`165.0` ms median). Setting `KIRO_PERMISSION_HOOK_TIMEOUT_SECS = 30` covers `boss-event`'s 12 s socket retry budget with >2x margin (48x normal concurrent production-adapter turnaround), and `KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS = 45` adds 15 s beyond the hook timeout before an unanswered `pending_interaction` is failed. |
