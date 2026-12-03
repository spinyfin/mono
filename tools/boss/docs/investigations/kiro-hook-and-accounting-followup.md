# Kiro hook failure boundaries and credit conversion

Date: 2026-12-03 UTC. This extends the [qualification report](kiro-driver-qualification.md) for CLI 3.8.1 / KAS 0.66.145. It adds 29 completed read-only permission trials and six no-tool accounting trials. All completed CLI processes exited 0; tool outcomes below come from correlated tool-result records. Three earlier attempts used an invalid agent permission shape, exited 4 before invoking the hook, and are excluded from the permission results.

## Findings

The hook issue is narrower than “hooks do not block.” Explicit denials work. A supervisor can convert failures of its child adapter into denials. Failure of the supervisor itself still permits an otherwise trusted operation. Native `ask` policy with a PermissionRequest hook prevented reads after approval-hook failures in headless mode, but a competing PreToolUse allow bypassed that path. This is a promising configuration to investigate, not a qualified replacement for mandatory interception.

No exact credit-to-token factor was found in the current official references. Controlled prompts yield a repeatable **context-estimate slope**, reported below with its limitations. The installed terminal bundle accepts optional token fields; their presence in a schema does not establish that the service supplies them. Terminal keystrokes remain unmeasured because interactive sessions are prohibited in this worker environment, not because Kiro failed a terminal test. Remote installation is not a prerequisite for this local investigation.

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

The [PermissionRequest contract](https://kiro.dev/docs/hooks/types/#permission-request) explains the headless result: failed or invalid answers fall back to the normal approval prompt. No interactive client was available to answer it. On a terminal, that fallthrough is an unresolved prompt, not proof of an executed tool or of bounded failure handling.

The competing-allow probe added a second hook to the same agent, triggered by PreToolUse, emitting `{"hookSpecificOutput":{"permissionDecision":"allow"}}` after recording its input. The read completed without invoking PermissionRequest even though `fs_read` had an `ask` rule and the approval command was missing. This is consistent with the documented early-allow path. It does not prove that allow overrides a native `deny` rule; that was not this probe.

A credible terminal candidate therefore requires native ask for every mediated capability, exclusion of competing allow hooks and native trust shortcuts, an approval adapter that returns explicit allow only after Boss authorizes the effective operands, and bounded handling of prompts when the adapter fails. The existing [permissions reference](https://kiro.dev/docs/permissions/) provides the native policy surface. Configuration integrity, protected/admin approvals, operand rewriting and actual terminal behavior still need qualification. Do not claim this candidate is impossible merely because trusted-tool PreToolUse failures permit execution, or claim it is qualified from these headless reads.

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

The larger interval corresponds to about **7.97678 credits per million added context-equivalent units** for this workload. This is the measured translation estimate, not a provider token rate. The smaller interval gives about 10.20–10.22 credits per million units. A single universal factor does not fit even these controlled observations. Hidden reasoning, backend caching and service billing rules were not controlled or exposed, so the measurements cannot identify which causes the difference. Do not assign the difference to caching without evidence.

Even a verified linear price rule would not recover the required categories from one scalar: `credits = a * input + b * output + c * cache_read + d * cache_write + auxiliary` is one equation with several unknown counts. This equation is an identifiability example, not an asserted Kiro formula. Visible prompt length omits system context and repeated requests; a context snapshot is not accumulated billed input; a fixed visible reply does not fix hidden reasoning. Keep observed credits authoritative and any estimate explicitly labeled. Exact token/cache experiment parity still requires provider counts or a separately approved change to that requirement.

## Why terminal controls were not exercised

The qualification restriction is the worker rule “Do not start interactive, stdin-driven sessions.” Its stated reason is that commands entered through such sessions are invisible to command guardrails. The restriction is not a missing Kiro executable, missing Mac authentication, unsupported OS, absent terminal hardware or a Kiro control failure. The CLI and authenticated headless inference both work here. No attempted PTY launch failed; none was attempted. Interpreting the rule to include a PTY controller that injects Kiro prompts is why that route was not used.

The [current terminal reference](https://kiro.dev/docs/cli/terminal-ui/) distinguishes Escape, which can cancel the agent or clear queued prompts, from Ctrl-C, which exits the session. It describes `/usage` as a credit/limit display. These documented distinctions make the previous headless SIGINT experiment insufficient evidence for a persistent-pane interrupt implementation. Generic Boss terminal tests passing also cannot establish Kiro's keystroke behavior.

The concrete remaining terminal qualification is: start a private owned pane with the pinned agent; submit a marker prompt; queue a second marker while the first runs; cancel with Escape; verify queue disposition and native turn boundaries; send a fresh prompt in the same session; exit with Ctrl-C; resume that exact session; and exercise missing/timed-out approval hooks while checking that no read completes before authorization. Capture screen output and native records together, including event timing and process exit statuses. This needs an environment explicitly permitted to drive the CLI terminal. It is missing coverage, not a negative product result, and does not justify abandoning the terminal design.

Remote executable discovery from the initial report is retained as inventory only. Installing or authenticating a remote host is not part of this local reassessment and does not prevent analyzing its hook and accounting contracts.

## Artifact identity and reproduction limits

The ordinary headless launch extracted its embedded runtime into a private directory selected by absolute `KIRO_RUNTIME_DIR`. The inspected files were under `3.8.1-e6c3abe4050e0b1f/`:

| Artifact                                                 | SHA-256                                                            |
| -------------------------------------------------------- | ------------------------------------------------------------------ |
| `tui.js`                                                 | `51ed7c69474c25f3cb35a33d63a8ccc6cb5bab03b0de8b9fd91cab281eb6e86d` |
| `kas/node_modules/@kiro/agent/dist/server/acp-server.js` | `8a5e4cb0a6bb83990580a6a5904ff0fad0dc62ba306baaa97b05760728e51614` |

The frontend executable hash remains the one in the original inventory. To inspect these observations without starting the TUI, hash the extracted files and search the KAS text for `resolveHookOutput`, `CommandAction`, and `parseHookDecision`; search the TUI text for `uncachedInputTokens`. Minified symbol names are not a supported API. The runtime was moved outside the Bazel workspace because its dependencies contain unrelated BUILD files. Raw private profiles and session records are not committed; this report preserves commands, selected projections, exact numeric values and artifact hashes without account or reasoning content.
